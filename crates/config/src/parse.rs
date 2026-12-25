//! Разбор init.yaml. Построчный порт jacred-go `app/config.go` (`parseYAMLIntoConfig`).
//!
//! Это не YAML-парсер, а автомат jacred-go, и совместимость здесь важнее
//! правильности: порядок проверок и их побочные эффекты повторяют Go ветка в ветку.
//! Golden-тесты (`tests/golden.rs`) сверяют результат с настоящим Go-кодом.
//!
//! Странности, которые сохранены намеренно, потому что от них зависит разбор
//! существующих файлов:
//! - ключ без значения в корне (`syncapi:`) — это заголовок секции, а не пустое значение;
//! - строка с `"` не очищается от комментария при поиске заголовка, так что
//!   `Rutor: # "x"` — не заголовок, и следующие строки достаются предыдущей секции;
//! - флаг «внутри `login:`» живёт до следующего вложенного заголовка трекера;
//! - встроенные списки (`synctrackers: [a, b]`) только очищают список, элементы
//!   читаются лишь блоком `- item`;
//! - отступ считается только пробелами.
//!
//! Одно намеренное отличие — см. [`unquote`].

use crate::types::{Config, ProxySettings, TrackerSettings};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListTarget {
    None,
    SyncTrackers,
    DisableTrackers,
    ProxyList,
}

fn list_key(k: &str) -> Option<ListTarget> {
    match k {
        "synctrackers" => Some(ListTarget::SyncTrackers),
        "disable_trackers" => Some(ListTarget::DisableTrackers),
        _ => None,
    }
}

/// Разбирает `text` поверх `cfg` и возвращает предупреждения о нечитаемых значениях
/// (текст как у jacred-go). Ключи, которых нет в файле, сохраняют значения из `cfg`.
pub fn parse_into(text: &str, cfg: &mut Config) -> Vec<String> {
    let mut warn = Vec::new();
    let text = text.replace("\r\n", "\n");

    let mut current_tracker: Option<String> = None;
    let mut current_proxy: Option<usize> = None;
    let mut section = String::new();
    let mut in_tracker_login = false;
    let mut list_target = ListTarget::None;

    for raw_line in text.split('\n') {
        let raw = raw_line.trim_end_matches(['\u{feff}', ' ', '\t']);
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "---" {
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches(' ').len();

        // Заголовок секции тоже может нести комментарий. Очищаем его, только если в
        // строке нет кавычек, чтобы значение вроде `p: "a: #b:"` не сошло за заголовок.
        let mut structural = trimmed;
        if !trimmed.contains('"') {
            structural = strip_inline_comment(trimmed);
            if structural.is_empty() {
                continue;
            }
        }

        if indent == 0
            && let Some(name) = structural.strip_suffix(':')
        {
            section = name.to_string();
            current_tracker = cfg
                .trackers
                .get(&section)
                .is_some()
                .then(|| section.clone());
            current_proxy = None;
            in_tracker_login = false;
            list_target = ListTarget::None;
            if let Some(target) = list_key(&section) {
                // `synctrackers:` на отдельной строке открывает блок `- item`.
                set_config_kv(cfg, &section, "", &mut warn);
                list_target = target;
            }
            if section == "globalproxy" {
                cfg.global_proxy.clear();
            }
            continue;
        }

        if section == "globalproxy" {
            if indent == 2 && trimmed.starts_with("- ") {
                cfg.global_proxy.push(ProxySettings::default());
                let idx = cfg.global_proxy.len() - 1;
                current_proxy = Some(idx);
                list_target = ListTarget::None;
                let rest = structural.strip_prefix("- ").unwrap_or(structural);
                if rest.contains(':') {
                    let (k, v) = split_kv(rest);
                    set_proxy_kv(&mut cfg.global_proxy[idx], "globalproxy", k, v, &mut warn);
                    if k == "list" {
                        list_target = ListTarget::ProxyList;
                    }
                }
                continue;
            }
            if let Some(idx) = current_proxy {
                if indent == 4 && trimmed.contains(':') {
                    let (k, v) = split_kv(trimmed);
                    set_proxy_kv(&mut cfg.global_proxy[idx], "globalproxy", k, v, &mut warn);
                    list_target = if k == "list" {
                        ListTarget::ProxyList
                    } else {
                        ListTarget::None
                    };
                    continue;
                }
                if indent >= 6 && trimmed.starts_with("- ") && list_target == ListTarget::ProxyList
                {
                    let item = trimmed.strip_prefix("- ").unwrap_or(trimmed);
                    cfg.global_proxy[idx]
                        .list
                        .push(unquote(strip_inline_comment(item)));
                    continue;
                }
            }
        }

        if let Some(name) = &current_tracker {
            if indent == 2
                && let Some(nested) = structural.strip_suffix(':')
            {
                in_tracker_login = nested == "login";
                continue;
            }
            let tracker = cfg
                .trackers
                .get_mut(name)
                .expect("current_tracker выставляется только для известной секции");
            if indent == 2 && trimmed.contains(':') {
                let (k, v) = split_kv(trimmed);
                set_tracker_kv(tracker, &section, k, v, &mut warn);
                continue;
            }
            if in_tracker_login && indent == 4 && trimmed.contains(':') {
                let (k, v) = split_kv(trimmed);
                match k {
                    "u" => tracker.login.u = unquote(v),
                    "p" => tracker.login.p = unquote(v),
                    _ => {}
                }
                continue;
            }
        }

        if indent == 2 && trimmed.contains(':') {
            let (k, v) = split_kv(trimmed);
            let handled = match section.as_str() {
                "evercache" => {
                    let e = &mut cfg.evercache;
                    match k {
                        "enable" => e.enable = parse_bool_at("evercache", k, v, &mut warn),
                        "validHour" => e.valid_hour = parse_int_at("evercache", k, v, &mut warn),
                        "maxOpenWriteTask" => {
                            e.max_open_write_task = parse_int_at("evercache", k, v, &mut warn)
                        }
                        "dropCacheTake" => {
                            e.drop_cache_take = parse_int_at("evercache", k, v, &mut warn)
                        }
                        _ => {}
                    }
                    true
                }
                "torznab" => {
                    match k {
                        "enable" => cfg.torznab.enable = parse_bool_at("torznab", k, v, &mut warn),
                        "enrichTitles" => {
                            cfg.torznab.enrich_titles = parse_bool_at("torznab", k, v, &mut warn)
                        }
                        _ => {}
                    }
                    true
                }
                "tracksinterval" => {
                    match k {
                        "task0" => {
                            cfg.tracks_interval.task0 =
                                parse_int_at("tracksinterval", k, v, &mut warn)
                        }
                        "task1" => {
                            cfg.tracks_interval.task1 =
                                parse_int_at("tracksinterval", k, v, &mut warn)
                        }
                        _ => {}
                    }
                    true
                }
                "flaresolverr_go" => {
                    let f = &mut cfg.flaresolverr_go;
                    match k {
                        "browser_backend" => f.browser_backend = unquote(v),
                        "browser_path" => f.browser_path = unquote(v),
                        "driver_path" => f.driver_path = unquote(v),
                        "headless" => {
                            f.headless = Some(parse_bool_at("flaresolverr_go", k, v, &mut warn))
                        }
                        "chrome_version" => f.chrome_version = unquote(v),
                        "max_concurrent_solves" => {
                            f.max_concurrent_solves =
                                parse_int_at("flaresolverr_go", k, v, &mut warn)
                        }
                        _ => {}
                    }
                    true
                }
                _ => false,
            };
            if handled {
                continue;
            }
        }

        if indent == 0 && trimmed.contains(':') {
            let (k, v) = split_kv(trimmed);
            set_config_kv(cfg, k, v, &mut warn);
            if let Some(target) = list_key(k) {
                list_target = target;
            } else if !v.is_empty() {
                list_target = ListTarget::None;
            }
        }

        if indent == 2 && trimmed.starts_with("- ") {
            let item = trimmed.strip_prefix("- ").unwrap_or(trimmed);
            let val = unquote(strip_inline_comment(item));
            match list_target {
                ListTarget::SyncTrackers => cfg.sync_trackers.push(val),
                ListTarget::DisableTrackers => cfg.disable_trackers.push(val),
                ListTarget::ProxyList | ListTarget::None => {}
            }
        }
    }
    warn
}

/// `key: value` → (ключ, значение без комментария). Без двоеточия — (строка, "").
pub(crate) fn split_kv(s: &str) -> (&str, &str) {
    match s.split_once(':') {
        Some((k, v)) => (k.trim(), strip_inline_comment(v)),
        None => (s.trim(), ""),
    }
}

/// Убирает YAML-комментарий в конце значения и обрезает пробелы.
///
/// `#` открывает комментарий, только если стоит в начале значения или после пробела
/// или табуляции, поэтому `#` внутри токенов (пароли, фрагменты URL, регулярки)
/// сохраняется. Внутри строки в двойных кавычках `#` — обычный символ, а всё после
/// закрывающей кавычки отбрасывается. Незакрытая кавычка возвращается как есть.
pub(crate) fn strip_inline_comment(v: &str) -> &str {
    let v = v.trim();
    let b = v.as_bytes();
    if b.is_empty() {
        return v;
    }
    if b[0] == b'"' {
        let mut i = 1;
        while i < b.len() {
            match b[i] {
                b'\\' => i += 1,
                b'"' => return &v[..=i],
                _ => {}
            }
            i += 1;
        }
        return v;
    }
    for i in 0..b.len() {
        if b[i] == b'#' && (i == 0 || b[i - 1] == b' ' || b[i - 1] == b'\t') {
            return v[..i].trim_end_matches([' ', '\t']);
        }
    }
    v
}

/// Снимает кавычки со значения. `null` — пустая строка.
///
/// Как в jacred-go, срезаются все `"` по краям. **Отличие от Go:** если значение
/// было в двойных кавычках и внутри есть обратная косая, `\\` и `\"` разэкранируются.
/// Запись (`yaml_quote_string`) экранирует их и в Go, а Go при чтении — нет, поэтому
/// пароль с `"` или `\` портился при каждом сохранении из `/settings`: экранирования
/// копились. Существующих файлов это не меняет: в значениях без обратной косой
/// результат тот же, что в Go (проверено на развёрнутом init.yaml и init.yaml.example —
/// таких значений там нет). Прочие последовательности (`\.`) остаются как есть.
pub(crate) fn unquote(v: &str) -> String {
    let v = v.trim();
    if v == "null" {
        return String::new();
    }
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        if inner.contains('\\') {
            return unescape(inner);
        }
    }
    v.trim_matches('"').to_string()
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && (next == '\\' || next == '"')
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

/// Значения без информации: остаются нулём без предупреждения.
fn is_blank_value(s: &str) -> bool {
    s.is_empty() || s == "null" || s == "~"
}

/// `Rutor.parseDelay` для ключа трекера, просто `listenport` для корневого.
fn key_path(section: &str, k: &str) -> String {
    if section.is_empty() {
        k.to_string()
    } else {
        format!("{section}.{k}")
    }
}

/// Целое с предупреждением, если не читается: иначе опечатка вроде `700O`
/// молча обнуляла бы задержку.
fn parse_int_at(section: &str, k: &str, v: &str, warn: &mut Vec<String>) -> i64 {
    let s = v.trim().trim_matches('"');
    if is_blank_value(s) {
        return 0;
    }
    match s.parse::<i64>() {
        Ok(n) => n,
        Err(_) => {
            warn.push(format!(
                "config: {}: {} is not a number — using 0",
                key_path(section, k),
                go_quote(s)
            ));
            0
        }
    }
}

/// Только `true`/`false` в любом регистре; `yes`, `on`, `1` и прочее — false с предупреждением.
fn parse_bool_at(section: &str, k: &str, v: &str, warn: &mut Vec<String>) -> bool {
    let s = v.trim().trim_matches('"');
    if is_blank_value(s) {
        return false;
    }
    if s.eq_ignore_ascii_case("true") {
        return true;
    }
    if !s.eq_ignore_ascii_case("false") {
        warn.push(format!(
            "config: {}: {} is not true/false — using false",
            key_path(section, k),
            go_quote(s)
        ));
    }
    false
}

fn set_tracker_kv(
    t: &mut TrackerSettings,
    section: &str,
    k: &str,
    v: &str,
    warn: &mut Vec<String>,
) {
    match k {
        "host" => t.host = unquote(v),
        "alias" => t.alias = unquote(v),
        "cookie" => t.cookie = unquote(v),
        "useproxy" => t.use_proxy = parse_bool_at(section, k, v, warn),
        "fetchmode" => t.fetch_mode = unquote(v),
        "useragent" => t.user_agent = unquote(v),
        "insecureSkipVerify" => t.insecure_skip_verify = parse_bool_at(section, k, v, warn),
        "parseDelay" => t.parse_delay = parse_int_at(section, k, v, warn),
        "log" => t.log = parse_bool_at(section, k, v, warn),
        _ => {}
    }
}

fn set_proxy_kv(p: &mut ProxySettings, section: &str, k: &str, v: &str, warn: &mut Vec<String>) {
    match k {
        "pattern" => p.pattern = unquote(v),
        "useAuth" => p.use_auth = parse_bool_at(section, k, v, warn),
        "username" => p.username = unquote(v),
        "password" => p.password = unquote(v),
        _ => {}
    }
}

fn set_config_kv(cfg: &mut Config, k: &str, v: &str, warn: &mut Vec<String>) {
    let mut num = || parse_int_at("", k, v, warn);
    match k {
        "listenip" => cfg.listen_ip = unquote(v),
        "listenport" => cfg.listen_port = num(),
        "apikey" => cfg.api_key = unquote(v),
        "devkey" => cfg.dev_key = unquote(v),
        "schedulerfile" => cfg.scheduler_file = unquote(v),
        "logFdbRetentionDays" => cfg.log_fdb_retention_days = num(),
        "logFdbMaxSizeMb" => cfg.log_fdb_max_size_mb = num(),
        "logFdbMaxFiles" => cfg.log_fdb_max_files = num(),
        "fdbPathLevels" => cfg.fdb_path_levels = num(),
        "syncapi" => cfg.sync_api = unquote(v),
        "maxreadfile" => cfg.max_read_file = num(),
        "timeStatsUpdate" => cfg.time_stats_update = num(),
        "timeSync" => cfg.time_sync = num(),
        "timeSyncSpidr" => cfg.time_sync_spidr = num(),
        "synctrackers" => cfg.sync_trackers.clear(),
        "disable_trackers" => cfg.disable_trackers.clear(),
        "tracksmod" => cfg.tracks_mod = num(),
        "tracksatempt" => cfg.tracks_attempt = num(),
        _ => {
            let flag = match k {
                "mergeduplicates" => &mut cfg.merge_duplicates,
                "mergenumduplicates" => &mut cfg.merge_num_duplicates,
                "scheduler" => &mut cfg.scheduler,
                "logParsers" => &mut cfg.log_parsers,
                "logFdb" => &mut cfg.log_fdb,
                "openstats" => &mut cfg.open_stats,
                "opensync" => &mut cfg.open_sync,
                "opensync_v1" => &mut cfg.open_sync_v1,
                "syncsport" => &mut cfg.sync_sport,
                "syncspidr" => &mut cfg.sync_spidr,
                "tracks" => &mut cfg.tracks,
                "trackslog" => &mut cfg.tracks_log,
                _ => return,
            };
            *flag = parse_bool_at("", k, v, warn);
        }
    }
}

/// Строка в кавычках, как `%q` в Go (`strconv.Quote`): так предупреждения совпадают
/// с jacred-go дословно.
pub fn go_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if !go_is_print(c) => {
                if (c as u32) < 0x10000 {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                } else {
                    out.push_str(&format!("\\U{:08x}", c as u32));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Приближение `unicode.IsPrint` из Go: управляющие символы, пробелы кроме
/// ASCII-пробела и невидимые символы форматирования — непечатаемые.
fn go_is_print(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    if c.is_control() || c.is_whitespace() {
        return false;
    }
    !matches!(c as u32,
        0x00AD | 0x061C | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E
        | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB
        | 0xE000..=0xF8FF)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Порт TestStripInlineComment.
    #[test]
    fn strip_inline_comment_cases() {
        let cases = [
            ("plain value", "7000", "7000"),
            (
                "comment after spaces",
                "7000    # ms between requests",
                "7000",
            ),
            ("comment after tab", "true\t# enable", "true"),
            ("comment with no gap is not a comment", "pa#ss", "pa#ss"),
            (
                "url fragment survives",
                "https://a.tv/x#frag",
                "https://a.tv/x#frag",
            ),
            ("value is only a comment", "# nothing here", ""),
            ("quoted value keeps hash", r#""pa # ss""#, r#""pa # ss""#),
            (
                "quoted value drops trailing comment",
                r#""127.0.0.1"   # "any" for all"#,
                r#""127.0.0.1""#,
            ),
            (
                "quoted empty then comment",
                r#""""   # your username"#,
                r#""""#,
            ),
            (
                "escaped quote inside",
                r#""a\"b # c"  # real comment"#,
                r#""a\"b # c""#,
            ),
            ("unterminated quote left alone", r#""oops"#, r#""oops"#),
            ("empty", "", ""),
            ("only spaces", "   ", ""),
            ("hash at end of bare word", "abc#", "abc#"),
        ];
        for (name, input, want) in cases {
            assert_eq!(strip_inline_comment(input), want, "{name}");
        }
    }

    // Порт TestParseIntAtWarnsOnGarbage.
    #[test]
    fn parse_int_at_warns_on_garbage() {
        let cases = [
            ("7000", 7000, false),
            (r#""7000""#, 7000, false),
            ("-1", -1, false),
            ("", 0, false),
            ("null", 0, false),
            ("~", 0, false),
            ("700O", 0, true),
            ("7000ms", 0, true),
            ("true", 0, true),
        ];
        for (input, want, want_warn) in cases {
            let mut warn = Vec::new();
            let got = parse_int_at("Rutor", "parseDelay", input, &mut warn);
            assert_eq!(got, want, "parse_int_at({input:?})");
            assert_eq!(
                !warn.is_empty(),
                want_warn,
                "предупреждение для {input:?}: {warn:?}"
            );
            if want_warn {
                assert!(warn[0].contains("Rutor.parseDelay"), "{warn:?}");
            }
        }
    }

    // Порт TestParseBoolAtWarnsOnGarbage.
    #[test]
    fn parse_bool_at_warns_on_garbage() {
        let cases = [
            ("true", true, false),
            ("TRUE", true, false),
            (r#""true""#, true, false),
            ("false", false, false),
            ("False", false, false),
            ("", false, false),
            ("null", false, false),
            ("yes", false, true),
            ("1", false, true),
            ("flase", false, true),
        ];
        for (input, want, want_warn) in cases {
            let mut warn = Vec::new();
            let got = parse_bool_at("", "log", input, &mut warn);
            assert_eq!(got, want, "parse_bool_at({input:?})");
            assert_eq!(
                !warn.is_empty(),
                want_warn,
                "предупреждение для {input:?}: {warn:?}"
            );
        }
    }

    #[test]
    fn warning_text_matches_go() {
        let mut warn = Vec::new();
        parse_int_at("Rutor", "parseDelay", "700O", &mut warn);
        parse_bool_at("", "log", "yes", &mut warn);
        assert_eq!(
            warn,
            [
                r#"config: Rutor.parseDelay: "700O" is not a number — using 0"#,
                r#"config: log: "yes" is not true/false — using false"#,
            ]
        );
    }

    #[test]
    fn go_quote_matches_strconv_quote() {
        assert_eq!(go_quote("abc"), r#""abc""#);
        assert_eq!(go_quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(go_quote("a\tb\n"), r#""a\tb\n""#);
        assert_eq!(go_quote("\x01"), r#""\x01""#);
        assert_eq!(go_quote("кириллица"), r#""кириллица""#);
        assert_eq!(go_quote("\u{feff}x\u{a0}"), r#""\ufeffx\u00a0""#);
    }

    #[test]
    fn unquote_matches_go_without_backslashes() {
        assert_eq!(unquote(r#""abc""#), "abc");
        assert_eq!(unquote("null"), "");
        assert_eq!(unquote(r#""""#), "");
        assert_eq!(unquote(r#""oops"#), "oops");
        assert_eq!(unquote(r#"""a"""#), "a");
        assert_eq!(unquote(r#""a"b""#), r#"a"b"#);
        assert_eq!(unquote(r"\.onion"), r"\.onion");
    }

    /// Намеренное отличие от Go: экранирования внутри кавычек снимаются, поэтому
    /// запись → чтение возвращает то же значение, а не копит обратные косые.
    #[test]
    fn unquote_reverses_yaml_quote_string() {
        assert_eq!(unquote(r#""a\"b""#), r#"a"b"#);
        assert_eq!(unquote(r#""p\\w:x""#), r"p\w:x");
        assert_eq!(unquote(r#""C:\path""#), r"C:\path");
        assert_eq!(unquote(r#""\.onion""#), r"\.onion");
    }
}
