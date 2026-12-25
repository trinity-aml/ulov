//! Файл расписания (`crontab`): порт `background/crontabfile.go` и разбора
//! расписания из `background/scheduler.go`.
//!
//! Файл — упорядоченный список строк: задание (`<расписание> curl "<адрес>"`,
//! закомментированное — выключенное) или текст, который проходит насквозь как
//! есть. Запись — точная обратная операция разбора: файл без правок после
//! разбора и записи совпадает байт в байт (в `crontab` jacred-go половина строк —
//! пояснения с замерами, и редактор не должен их терять).

use std::io::{self, Read};
use std::path::Path;
use std::sync::LazyLock;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::go_quote;
use ulov_cron::goregex;

/// `jobLineRe`: пять полей расписания, затем `curl`, флаги и адрес в кавычках.
static JOB_LINE: LazyLock<Regex> = LazyLock::new(|| {
    goregex::re(
        r#"^(\S+)\s+(\S+)\s+(\S+)\s+(\S+)\s+(\S+)\s+curl\s+((?:-[a-zA-Z]+\s+)*)["']([^"']+)["']\s*$"#,
    )
});

/// `bufio.Scanner` с буфером до 1 МиБ: строка такой длины — ошибка чтения.
const MAX_LINE: usize = 1024 * 1024;

/// `CrontabEntry`: задание или строка текста.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Entry {
    pub line: i64,
    /// `job` или `text` (из JSON может прийти что угодно: не `job` — текст).
    pub kind: String,
    pub text: String,
    pub spec: String,
    pub url: String,
    pub flags: String,
    pub disabled: bool,
    /// Отступ строки; в JSON его нет.
    pub indent: String,
    /// Пробелы между расписанием и `curl`; в JSON их нет.
    pub gap: String,
}

ulov_cron::go_decode_struct!(Entry, "a crontab entry", {
    "line" => line, "kind" => kind, "text" => text, "spec" => spec,
    "url" => url, "flags" => flags, "disabled" => disabled,
});

impl Entry {
    pub(crate) fn is_job(&self) -> bool {
        self.kind == "job"
    }
}

/// Строки файла, как их отдаёт `bufio.Scanner` (`ScanLines`): без `\n` и без
/// `\r` перед ним. Строка в 1 МиБ и длиннее — ошибка, чтение на ней кончается.
pub(crate) fn scan_lines(data: &[u8]) -> (Vec<&[u8]>, Option<String>) {
    let mut lines = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let (line, next) = match rest.iter().position(|&b| b == b'\n') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        if line.len() >= MAX_LINE {
            return (lines, Some("bufio.Scanner: token too long".into()));
        }
        lines.push(line.strip_suffix(b"\r").unwrap_or(line));
        rest = next;
    }
    (lines, None)
}

/// `ParseCrontabEntries`. Предупреждения называют строки, похожие на задание,
/// но негодные; они остаются текстом.
pub(crate) fn parse_entries(data: &[u8]) -> (Vec<Entry>, Vec<String>) {
    let (lines, err) = scan_lines(data);
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for (i, raw) in lines.into_iter().enumerate() {
        let n = i as i64 + 1;
        let raw = ulov_cron::gojson::go_lossy_utf8(raw);
        let body = raw.trim();
        let (candidate, disabled) = match body.strip_prefix('#') {
            Some(rest) => (rest.trim(), true),
            None => (body, false),
        };
        if let Some(mut e) = parse_job_line(candidate) {
            e.line = n;
            e.disabled = disabled;
            e.indent = leading_space(&raw).to_string();
            entries.push(e);
            continue;
        }
        if !disabled && !body.is_empty() {
            warnings.push(format!(
                "line {n} is not a `<schedule> curl \"<url>\"` job and is kept as text: {body}"
            ));
        }
        entries.push(Entry {
            line: n,
            kind: "text".into(),
            text: raw.into_owned(),
            ..Entry::default()
        });
    }
    if let Some(e) = err {
        warnings.push(format!("read error: {e}"));
    }
    (entries, warnings)
}

fn parse_job_line(s: &str) -> Option<Entry> {
    let m = JOB_LINE.captures(s)?;
    let fields: Vec<&str> = (1..=5)
        .map(|i| m.get(i).map_or("", |g| g.as_str()))
        .collect();
    parse_schedule(&fields).ok()?;
    // Расписание — как написано, с выравниванием столбцов.
    let (mut spec, mut gap) = (fields.join(" "), "    ".to_string());
    if let Some(i) = s.find("curl").filter(|&i| i > 0) {
        let head = &s[..i];
        let trimmed = head.trim_end_matches([' ', '\t']);
        gap = head[trimmed.len()..].to_string();
        spec = trimmed.to_string();
    }
    Some(Entry {
        kind: "job".into(),
        spec,
        url: m[7].to_string(),
        flags: m[6].trim().to_string(),
        gap,
        ..Entry::default()
    })
}

fn leading_space(s: &str) -> &str {
    &s[..s.len() - s.trim_start_matches([' ', '\t']).len()]
}

/// `RenderCrontabEntries`: обратная операция разбора.
pub(crate) fn render(entries: &[Entry]) -> String {
    let mut b = String::new();
    for e in entries {
        if !e.is_job() {
            b.push_str(&e.text);
            b.push('\n');
            continue;
        }
        if e.disabled {
            b.push_str("# ");
        }
        b.push_str(&e.indent);
        b.push_str(e.spec.trim_matches([' ', '\t']));
        b.push_str(if e.gap.is_empty() { "    " } else { &e.gap });
        b.push_str("curl");
        let flags = e.flags.trim();
        if !flags.is_empty() {
            b.push(' ');
            b.push_str(flags);
        }
        b.push_str(" \"");
        b.push_str(&e.url);
        b.push_str("\"\n");
    }
    b
}

/// `ValidateCrontabEntries`: все ошибки предложенного файла разом.
pub(crate) fn validate(entries: &[Entry]) -> Vec<String> {
    let mut errs = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if !e.is_job() {
            if e.text.contains(['\n', '\r']) {
                errs.push(format!(
                    "entry {}: a text line cannot contain a line break",
                    i + 1
                ));
            }
            continue;
        }
        let spec = e.spec.trim();
        let q = go_quote(spec);
        let fields: Vec<&str> = spec.split_whitespace().collect();
        if fields.len() != 5 {
            errs.push(format!(
                "{q}: a schedule needs 5 fields, got {}",
                fields.len()
            ));
        } else if let Err(err) = parse_schedule(&fields) {
            errs.push(format!("{q}: {err}"));
        }

        let u = e.url.trim();
        if u.is_empty() {
            errs.push(format!("{q}: the URL is empty"));
        } else if u.contains(['"', '\'', '\n', '\r', ' ', '\t']) {
            errs.push(format!(
                "{q}: the URL contains a quote, space or line break"
            ));
        } else if !u.starts_with("http://") && !u.starts_with("https://") && !u.starts_with('/') {
            errs.push(format!(
                "{q}: the URL must start with http://, https:// or /"
            ));
        }

        for part in e.flags.split_whitespace() {
            if !part.starts_with('-') || part.contains(['"', '\'']) {
                errs.push(format!("{q}: {} is not a curl flag", go_quote(part)));
            }
        }
    }
    errs
}

fn count_jobs(entries: &[Entry]) -> usize {
    entries.iter().filter(|e| e.is_job()).count()
}

/// `WriteCrontabEntries`: через `<путь>.tmp`, и только если записанное снова
/// разбирается в те же задания. `shown` — путь, как его пишет конфиг: им
/// называют файл ошибки.
pub(crate) fn write(path: &Path, shown: &Path, entries: &[Entry]) -> Result<(), String> {
    let errs = validate(entries);
    if !errs.is_empty() {
        return Err(errs.join("; "));
    }
    let body = render(entries);
    let (back, _) = parse_entries(body.as_bytes());
    let (got, want) = (count_jobs(&back), count_jobs(entries));
    if got != want {
        return Err(format!(
            "refusing to write: {} job(s) would no longer parse back",
            want - got
        ));
    }
    let nonempty = |d: &&Path| !d.as_os_str().is_empty() && *d != Path::new(".");
    if let Some(dir) = path.parent().filter(nonempty) {
        let named = shown.parent().filter(nonempty).unwrap_or(dir);
        std::fs::create_dir_all(dir).map_err(|e| go_path_error("mkdir", named, &e))?;
    }
    let with_tmp = |p: &Path| {
        let mut t = p.as_os_str().to_owned();
        t.push(".tmp");
        std::path::PathBuf::from(t)
    };
    let (tmp, tmp_shown) = (with_tmp(path), with_tmp(shown));
    std::fs::write(&tmp, body).map_err(|e| go_path_error("open", &tmp_shown, &e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        format!(
            "rename {} {}: {}",
            tmp_shown.display(),
            shown.display(),
            go_errno_text(&e)
        )
    })
}

/// `ReadCrontabFile`. Ошибка чтения посреди файла — предупреждение, как у
/// `bufio.Scanner`.
pub(crate) fn read_file(path: &Path, shown: &Path) -> Result<(Vec<Entry>, Vec<String>), String> {
    let mut f = std::fs::File::open(path).map_err(|e| go_path_error("open", shown, &e))?;
    let mut data = Vec::new();
    if let Err(e) = f.read_to_end(&mut data) {
        let (entries, mut warnings) = parse_entries(&data);
        warnings.push(format!("read error: {}", go_path_error("read", shown, &e)));
        return Ok((entries, warnings));
    }
    Ok(parse_entries(&data))
}

/// `*fs.PathError` Go: `<операция> <путь>: <текст errno>`.
pub(crate) fn go_path_error(op: &str, path: &Path, e: &io::Error) -> String {
    format!("{op} {}: {}", path.display(), go_errno_text(e))
}

/// Текст errno, как у `syscall.Errno.Error()`: строка strerror со строчной
/// первой буквой и без «(os error N)».
pub(crate) fn go_errno_text(e: &io::Error) -> String {
    let text = e.to_string();
    let text = match e.raw_os_error() {
        Some(code) => text
            .strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&text)
            .to_string(),
        None => text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => text,
    }
}

/// Разобранное расписание из пяти полей, по набору флагов на поле.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Schedule {
    minute: [bool; 60],
    hour: [bool; 24],
    /// 1..31
    dom: [bool; 32],
    /// 1..12
    month: [bool; 13],
    /// 0..6, воскресенье — 0
    dow: [bool; 7],
    /// Если заданы и день месяца, и день недели, день подходит по любому из них.
    dom_restricted: bool,
    dow_restricted: bool,
}

/// `parseSchedule`.
pub(crate) fn parse_schedule(f: &[&str]) -> Result<Schedule, String> {
    if f.len() != 5 {
        return Err(format!("want 5 fields, got {}", f.len()));
    }
    let mut s = Schedule {
        minute: [false; 60],
        hour: [false; 24],
        dom: [false; 32],
        month: [false; 13],
        dow: [false; 7],
        dom_restricted: f[2] != "*",
        dow_restricted: f[4] != "*",
    };
    fill_field(&mut s.minute, f[0], 0).map_err(|e| format!("minute: {e}"))?;
    fill_field(&mut s.hour, f[1], 0).map_err(|e| format!("hour: {e}"))?;
    fill_field(&mut s.dom[1..], f[2], 1).map_err(|e| format!("day of month: {e}"))?;
    fill_field(&mut s.month[1..], f[3], 1).map_err(|e| format!("month: {e}"))?;
    fill_field(&mut s.dow, f[4], 0).map_err(|e| format!("day of week: {e}"))?;
    Ok(s)
}

/// `fillField`: одно поле cron в флаги; `base` — значение `bits[0]`.
fn fill_field(bits: &mut [bool], field: &str, base: i64) -> Result<(), String> {
    let top = base + bits.len() as i64 - 1;
    for part in field.split(',') {
        let mut part = part.trim();
        if part.is_empty() {
            return Err(format!("empty element in {}", go_quote(field)));
        }
        let mut step = 1;
        if let Some(i) = part.find('/') {
            match atoi(&part[i + 1..]) {
                Some(n) if n > 0 => step = n,
                _ => return Err(format!("bad step in {}", go_quote(part))),
            }
            part = &part[..i];
        }
        let (mut lo, mut hi) = (base, top);
        if part != "*" {
            if let Some(i) = part.find('-') {
                match (atoi(part[..i].trim()), atoi(part[i + 1..].trim())) {
                    (Some(a), Some(b)) => (lo, hi) = (a, b),
                    _ => return Err(format!("bad range in {}", go_quote(part))),
                }
            } else {
                let Some(n) = atoi(part) else {
                    return Err(format!("bad value {}", go_quote(part)));
                };
                // Значение с шагом — «отсюда и дальше», как у cron: 5/10 — 5,15,25,…
                lo = n;
                if step == 1 {
                    hi = n;
                }
            }
        }
        if lo < base || hi > top || lo > hi {
            return Err(format!("{} is out of range", go_quote(part)));
        }
        // У Go `v += step` с огромным шагом переполняется, и индекс уходит за
        // край массива (паника); здесь перебор просто кончается.
        let mut v = lo;
        while v <= hi {
            bits[(v - base) as usize] = true;
            match v.checked_add(step) {
                Some(n) => v = n,
                None => break,
            }
        }
    }
    Ok(())
}

/// `strconv.Atoi`: знак и десятичные цифры, переполнение — ошибка.
fn atoi(s: &str) -> Option<i64> {
    s.parse().ok()
}

impl Schedule {
    /// `matches`: подходит ли минута `t` в зоне `tz`.
    pub(crate) fn matches(&self, t: Timestamp, tz: &TimeZone) -> bool {
        let dt = tz.to_datetime(t);
        if !self.minute[dt.minute() as usize]
            || !self.hour[dt.hour() as usize]
            || !self.month[dt.month() as usize]
        {
            return false;
        }
        let dom = self.dom[dt.day() as usize];
        let dow = self.dow[dt.weekday().to_sunday_zero_offset() as usize];
        match (self.dom_restricted, self.dow_restricted) {
            (true, true) => dom || dow,
            (true, false) => dom,
            (false, true) => dow,
            (false, false) => true,
        }
    }
}

/// `NextRun`: когда расписание сработает после `from` (по минутам в зоне
/// `tz`); `None`, если не в пределах года (30 февраля не наступит).
pub(crate) fn next_run(spec: &str, from: Timestamp, tz: &TimeZone) -> Option<Timestamp> {
    let fields: Vec<&str> = spec.split_whitespace().collect();
    let sch = parse_schedule(&fields).ok()?;
    // `Truncate(time.Minute)` считает от нулевого времени Go, а оно кратно
    // минуте от эпохи Unix.
    let mut t = from.as_second().div_euclid(60) * 60 + 60;
    for _ in 0..366 * 24 * 60 {
        let ts = Timestamp::from_second(t).ok()?;
        if sch.matches(ts, tz) {
            return Some(ts);
        }
        t += 60;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `NextRun` Go на расписаниях и моментах в двух зонах, с переходом на
    /// летнее время и обратно (`tools/server-golden`, `nextrun.json`).
    #[test]
    fn next_run_matches_go() {
        #[derive(serde::Deserialize)]
        struct Row {
            spec: String,
            zone: String,
            from: String,
            next: String,
        }
        let rows: Vec<Row> =
            serde_json::from_str(include_str!("../tests/golden/nextrun.json")).unwrap();
        assert!(rows.len() > 100);
        for r in rows {
            let tz = TimeZone::get(&r.zone).unwrap();
            let from: Timestamp = r.from.parse().unwrap();
            let got = next_run(&r.spec, from, &tz);
            let want = (!r.next.is_empty()).then(|| r.next.parse::<Timestamp>().unwrap());
            assert_eq!(got, want, "{:?} от {} ({})", r.spec, r.from, r.zone);
        }
    }

    /// Отступ, выравнивание расписания и промежуток до `curl` переживают
    /// разбор и запись (`ParseCrontabEntries` и `RenderCrontabEntries`).
    #[test]
    fn indent_and_alignment_render_back() {
        let src = "  */5 *  * * *\tcurl -s \"http://x/a\"\n# 0 3 * * 1-5   curl \"/b\"\n\t# note\n";
        let (entries, warnings) = parse_entries(src.as_bytes());
        assert!(warnings.is_empty());
        assert_eq!(render(&entries), src);
    }

    /// Огромный шаг: у Go `v += step` переполняется и `fillField` падает с
    /// выходом за массив; здесь перебор кончается.
    #[test]
    fn a_huge_step_does_not_overflow() {
        let sch = parse_schedule(&["1-59/9223372036854775807", "*", "*", "*", "*"]).unwrap();
        let tz = TimeZone::UTC;
        let from: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
        assert!(sch.matches("2026-01-01T00:01:00Z".parse().unwrap(), &tz));
        assert!(!sch.matches("2026-01-01T00:02:00Z".parse().unwrap(), &tz));
        assert_eq!(
            next_run("1-59/9223372036854775807 * * * *", from, &tz),
            Some("2026-01-01T00:01:00Z".parse().unwrap())
        );
    }

    // Порт TestTextLinesSurviveVerbatim и TestDisabledJobRoundTrips.
    #[test]
    fn text_and_disabled_jobs_round_trip() {
        let src = "# a note\n\n*/5 * * * *    curl -s \"http://x/a\"\n# trailing note\n";
        let (entries, warnings) = parse_entries(src.as_bytes());
        assert!(warnings.is_empty());
        assert_eq!(entries.len(), 4);
        assert_eq!(
            (entries[0].kind.as_str(), entries[0].text.as_str()),
            ("text", "# a note")
        );
        assert_eq!(entries[2].url, "http://x/a");
        assert_eq!(render(&entries), src);

        let src = "# */5 * * * *    curl -s \"http://x/a\"\n";
        let (entries, warnings) = parse_entries(src.as_bytes());
        assert!(warnings.is_empty());
        assert!(entries[0].is_job() && entries[0].disabled);
        assert_eq!(render(&entries), src);
    }

    #[test]
    fn scanner_limits_like_go() {
        let long = format!("{}\nnext\n", "x".repeat(MAX_LINE - 1));
        let (entries, warnings) = parse_entries(long.as_bytes());
        assert_eq!(entries.len(), 2);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        let too_long = format!("ok\n{}\nnext\n", "x".repeat(MAX_LINE));
        let (entries, warnings) = parse_entries(too_long.as_bytes());
        assert_eq!(entries.len(), 1);
        assert_eq!(
            warnings.last().map(String::as_str),
            Some("read error: bufio.Scanner: token too long")
        );
        let (entries, _) = parse_entries(b"a\r\nb\rc\r");
        let texts: Vec<&str> = entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["a", "b\rc"]);
    }

    #[test]
    fn errno_text_like_go() {
        let e = io::Error::from_raw_os_error(2);
        assert_eq!(go_errno_text(&e), "no such file or directory");
        let e = io::Error::from_raw_os_error(21);
        assert_eq!(go_errno_text(&e), "is a directory");
    }
}
