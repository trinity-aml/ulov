//! `/admin/backup` и `/admin/backup/restore`: порт `server/backup.go`.
//!
//! Архив настроек и состояния — то, что не восстановит ни один парсер:
//! `init.yaml`, `crontab`, реестр Cloudflare, итоги обходов, курсоры задач.
//! Базы в нём нет. Пароли и сессии (`init.yaml` с логинами, `Data/cookie/`) —
//! только по `?credentials=1`; архив без них при восстановлении живые не стирает.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;

use axum::http::Method;
use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::de::{Deserializer, Error as _};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use ulov_config::{Config, LoginSettings, Trackers, go_quote};
use ulov_cron::gojson::{self, GoDecode};
use ulov_filedb::GoTime;
use ulov_filedb::gotime;

use crate::admin::{bad_ip, create_temp, is_local_request, limited};
use crate::crontab::{self, go_errno_text, go_path_error};
use crate::{Request, Response, Server};

/// `backupMaxUpload`: настоящий архив — килобайты.
const MAX_UPLOAD: usize = 16 << 20;
const MANIFEST: &str = "MANIFEST.json";
/// Вид архива — как у jacred-go: архивы двух программ взаимозаменяемы.
const KIND: &str = "jacred-settings";

/// `backupStatePatterns`: файлы `Data/temp`, которые стоит переносить.
/// `stats.json` выводится из базы и пересчитывается сам.
fn state_wanted(name: &str) -> bool {
    matches!(
        name,
        "cf_auto.json" | "tracker_runs.json" | "subsplease_shows.json"
    ) || (!name.contains('/')
        && (name.ends_with("_taskParse.json") || name.ends_with("_parseAllCycle.json")))
}

/// `stripConfigCredentials`: копия конфига без секретов.
fn strip_credentials(mut cfg: Config) -> Config {
    cfg.api_key.clear();
    cfg.dev_key.clear();
    for p in &mut cfg.global_proxy {
        p.username.clear();
        p.password.clear();
    }
    for name in Trackers::NAMES {
        if let Some(t) = cfg.trackers.get_mut(name) {
            t.cookie.clear();
            t.login = LoginSettings::default();
        }
    }
    cfg
}

/// `mergeConfigCredentials`: секреты живого конфига там, где в архиве их нет.
/// Прокси — по позиции и только если их столько же.
fn merge_credentials(mut cfg: Config, live: &Config) -> Config {
    if cfg.api_key.is_empty() {
        cfg.api_key = live.api_key.clone();
    }
    if cfg.dev_key.is_empty() {
        cfg.dev_key = live.dev_key.clone();
    }
    if cfg.global_proxy.len() == live.global_proxy.len() {
        for (p, old) in cfg.global_proxy.iter_mut().zip(&live.global_proxy) {
            if p.username.is_empty() {
                p.username = old.username.clone();
            }
            if p.password.is_empty() {
                p.password = old.password.clone();
            }
        }
    }
    for name in Trackers::NAMES {
        let (Some(cur), Some(old)) = (cfg.trackers.get_mut(name), live.trackers.get(name)) else {
            continue;
        };
        if cur.cookie.is_empty() {
            cur.cookie = old.cookie.clone();
        }
        if cur.login.u.is_empty() && cur.login.p.is_empty() {
            cur.login = old.login.clone();
        }
    }
    cfg
}

/// `os.ReadFile` с текстом ошибки Go (путь — `shown`) и признаком «файла нет».
fn read_file(path: &Path, shown: &Path) -> Result<Vec<u8>, (bool, String)> {
    let mut f = std::fs::File::open(path).map_err(|e| {
        (
            e.kind() == io::ErrorKind::NotFound,
            go_path_error("open", shown, &e),
        )
    })?;
    let mut b = Vec::new();
    f.read_to_end(&mut b)
        .map_err(|e| (false, go_path_error("read", shown, &e)))?;
    Ok(b)
}

/// `os.ReadDir`: обычные файлы и прочее (без перехода по ссылкам), по имени.
/// Каталога нет — пусто.
fn read_dir(dir: &Path) -> Result<Vec<(String, bool)>, String> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "{}: {}",
                dir.display(),
                go_path_error("open", dir, &e)
            ));
        }
    };
    let mut out = Vec::new();
    for e in rd {
        let e = e.map_err(|e| {
            format!(
                "{}: {}",
                dir.display(),
                go_path_error("readdirent", dir, &e)
            )
        })?;
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        out.push((e.file_name().to_string_lossy().into_owned(), is_dir));
    }
    out.sort();
    Ok(out)
}

/// `BackupManifest`.
#[derive(Serialize)]
struct ManifestOut<'a> {
    kind: &'a str,
    version: &'a str,
    #[serde(rename = "gitSha", skip_serializing_if = "str::is_empty")]
    git_sha: &'a str,
    created: String,
    credentials: bool,
    files: Vec<&'a str>,
}

/// `collectBackup`: файлы архива в памяти.
fn collect(s: &Server, with_credentials: bool) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut files = BTreeMap::new();
    let mut cfg = (*s.config()).clone();
    if !with_credentials {
        cfg = strip_credentials(cfg);
    }
    files.insert(
        "init.yaml".to_string(),
        ulov_config::marshal_yaml(&cfg).into_bytes(),
    );

    let (shown, path) = s.scheduler_file();
    match read_file(&path, Path::new(&shown)) {
        Ok(b) => {
            files.insert("crontab".to_string(), b);
        }
        Err((true, _)) => {}
        Err((false, e)) => return Err(format!("crontab: {e}")),
    }

    let data = s.db.data_dir();
    let temp = data.join("temp");
    for (name, is_dir) in read_dir(&temp)? {
        if is_dir || !state_wanted(&name) {
            continue;
        }
        let p = temp.join(&name);
        let b = read_file(&p, &p).map_err(|(_, e)| format!("{name}: {e}"))?;
        files.insert(format!("temp/{name}"), b);
    }
    if with_credentials {
        let cookie = data.join("cookie");
        for (name, is_dir) in read_dir(&cookie)? {
            if is_dir || !name.ends_with(".json") {
                continue;
            }
            let p = cookie.join(&name);
            let b = read_file(&p, &p).map_err(|(_, e)| format!("{name}: {e}"))?;
            files.insert(format!("cookie/{name}"), b);
        }
    }

    let manifest = ManifestOut {
        kind: KIND,
        version: &s.version.version,
        git_sha: &s.version.git_sha,
        created: gotime::format_rfc3339_nano(GoTime::now()),
        credentials: with_credentials,
        files: files.keys().map(String::as_str).collect(),
    };
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    files.insert(
        MANIFEST.to_string(),
        gojson::escape_html(&text).into_bytes(),
    );
    Ok(files)
}

/// `handleAdminBackup`: архив настроек; `?credentials=1` — с паролями и сессиями.
pub(crate) fn backup(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    if req.method != Method::GET {
        return Response::json_line(405, &json!({"ok": false, "error": "GET only"}))
            .with_header("Allow", "GET");
    }
    let with_creds = parse_bool(&req.query().get("credentials"));
    let files = match collect(s, with_creds) {
        Ok(f) => f,
        Err(e) => return Response::json_line(500, &json!({"ok": false, "error": e})),
    };
    let date = gotime::local_date_today();
    let name = if with_creds {
        format!("ulov-settings-secrets-{date}.tar.gz")
    } else {
        format!("ulov-settings-{date}.tar.gz")
    };
    Response {
        status: 200,
        headers: vec![
            ("Content-Type", "application/gzip".into()),
            (
                "Content-Disposition",
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        body: write_archive(&files),
    }
}

/// `strconv.ParseBool`; негодное — false.
fn parse_bool(v: &str) -> bool {
    matches!(v, "1" | "t" | "T" | "TRUE" | "true" | "True")
}

/// `writeBackupArchive`: tar.gz, как `archive/tar` без явного формата (USTAR,
/// иначе PAX), файлы по имени, права 0600, время — сейчас с точностью до секунды.
fn write_archive(files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    // `ModTime.Round(time.Second)`.
    let nanos = GoTime::now().unix_nanos();
    let mtime = (nanos.div_euclid(1_000_000_000)
        + i128::from(nanos.rem_euclid(1_000_000_000) >= 500_000_000)) as i64;
    let mut tar = Vec::new();
    for (name, body) in files {
        write_tar_entry(&mut tar, name, body, mtime);
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar).expect("запись в память");
    gz.finish().expect("запись в память")
}

const BLOCK: usize = 512;

fn write_tar_entry(out: &mut Vec<u8>, name: &str, body: &[u8], mtime: i64) {
    let ascii = name.is_ascii();
    let (prefix, short) = if ascii && name.len() <= 100 {
        (None, name.to_string())
    } else if let Some((p, s)) = split_ustar_path(name) {
        (Some(p.to_string()), s.to_string())
    } else {
        // PAX: путь — записью `path`, в заголовке — его ASCII-часть.
        let record = pax_record("path", name);
        let (dir, file) = match name.rfind('/') {
            Some(i) => (&name[..=i], &name[i + 1..]),
            None => ("", name),
        };
        let pax_name = clean_join(dir, file);
        let mut h = [0u8; BLOCK];
        let mut pax_name = to_ascii(&pax_name);
        pax_name.truncate(100);
        let pax_name = pax_name.trim_end_matches('/');
        format_string(&mut h[0..100], pax_name);
        format_octal(&mut h[100..108], 0);
        format_octal(&mut h[108..116], 0);
        format_octal(&mut h[116..124], 0);
        format_octal(&mut h[124..136], record.len() as i64);
        format_octal(&mut h[136..148], 0);
        h[156] = b'x';
        finish_header(&mut h);
        out.extend_from_slice(&h);
        push_padded(out, record.as_bytes());
        (None, to_ascii(name))
    };
    let mut h = [0u8; BLOCK];
    format_string(&mut h[0..100], &short);
    format_octal(&mut h[100..108], 0o600);
    format_octal(&mut h[108..116], 0);
    format_octal(&mut h[116..124], 0);
    format_octal(&mut h[124..136], body.len() as i64);
    format_octal(&mut h[136..148], mtime);
    h[156] = b'0';
    format_octal(&mut h[329..337], 0);
    format_octal(&mut h[337..345], 0);
    if let Some(p) = prefix {
        format_string(&mut h[345..500], &p);
    }
    finish_header(&mut h);
    out.extend_from_slice(&h);
    push_padded(out, body);
}

/// `path.Join(dir, "PaxHeaders.0", file)`.
fn clean_join(dir: &str, file: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        format!("PaxHeaders.0/{file}")
    } else {
        format!("{dir}/PaxHeaders.0/{file}")
    }
}

/// `toASCII`: без не-ASCII и NUL.
fn to_ascii(s: &str) -> String {
    s.chars().filter(|&c| c.is_ascii() && c != '\0').collect()
}

/// `formatPAXRecord`.
fn pax_record(k: &str, v: &str) -> String {
    let mut size = k.len() + v.len() + 3;
    size += size.to_string().len();
    let mut record = format!("{size} {k}={v}\n");
    if record.len() != size {
        size = record.len();
        record = format!("{size} {k}={v}\n");
    }
    record
}

/// `splitUSTARPath`.
fn split_ustar_path(name: &str) -> Option<(&str, &str)> {
    let mut length = name.len();
    if length <= 100 || !name.is_ascii() {
        return None;
    } else if length > 156 {
        length = 156;
    } else if name.as_bytes()[length - 1] == b'/' {
        length -= 1;
    }
    let i = name[..length].rfind('/')?;
    let (nlen, plen) = (name.len() - i - 1, i);
    if i == 0 || nlen > 100 || nlen == 0 || plen > 155 {
        return None;
    }
    Some((&name[..i], &name[i + 1..]))
}

/// `formatter.formatString`: строка и NUL, если есть место. У обрезанной
/// строки `/` на последнем месте поля заменяется концом строки.
fn format_string(b: &mut [u8], s: &str) {
    let n = s.len().min(b.len());
    b[..n].copy_from_slice(&s.as_bytes()[..n]);
    if s.len() < b.len() {
        b[s.len()] = 0;
    }
    if s.len() > b.len() && b[b.len() - 1] == b'/' {
        let n = s[..b.len() - 1].trim_end_matches('/').len();
        b[n] = 0;
    }
}

/// `formatter.formatOctal`: восьмеричное с ведущими нулями и местом для NUL.
fn format_octal(b: &mut [u8], x: i64) {
    let s = format!("{x:o}");
    let pad = b.len().saturating_sub(s.len() + 1);
    format_string(b, &format!("{}{s}", "0".repeat(pad)));
}

/// `setFormat(FormatUSTAR)`: магия, версия и контрольная сумма.
fn finish_header(h: &mut [u8; BLOCK]) {
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].fill(b' ');
    let sum: i64 = h.iter().map(|&b| i64::from(b)).sum();
    format_octal(&mut h[148..155], sum);
    h[155] = b' ';
}

fn push_padded(out: &mut Vec<u8>, body: &[u8]) {
    out.extend_from_slice(body);
    let rem = body.len() % BLOCK;
    if rem != 0 {
        out.extend(std::iter::repeat_n(0u8, BLOCK - rem));
    }
}

/// Члены архива по имени и пропущенные имена.
type Members = (BTreeMap<String, Vec<u8>>, Vec<String>);

/// Ошибка чтения архива и пропущенные к ней имена (`null`, если их нет).
type ArchiveError = (String, Option<Vec<String>>);

/// `readBackupArchive`: только члены из белого списка; имя из архива никогда
/// не становится путём на диске.
fn read_archive(body: &[u8]) -> Result<Members, ArchiveError> {
    let body = limited(body, MAX_UPLOAD);
    check_gzip_header(body).map_err(|e| (format!("not a gzip archive: {e}"), None))?;
    let mut archive = tar::Archive::new(MultiGzDecoder::new(body));
    let entries = archive
        .entries()
        .map_err(|e| (format!("not a readable tar archive: {e}"), None))?;
    let mut files = BTreeMap::new();
    let mut skipped = Vec::new();
    for entry in entries {
        let mut entry = entry.map_err(|e| (format!("not a readable tar archive: {e}"), None))?;
        let raw_name = gojson::go_lossy_utf8(&entry.path_bytes()).into_owned();
        // Байт флага как есть: `EntryType::as_byte` отдаёт `\0` как `'0'`.
        let flag = entry.header().as_bytes()[156];
        // `TypeRegA` (`\0`) с `/` в конце Go считает каталогом.
        let regular = flag == b'0' || (flag == 0 && !raw_name.ends_with('/'));
        if !regular {
            skipped.push(format!("{raw_name} (not a regular file)"));
            continue;
        }
        let name = clean_path(&raw_name);
        if !member_allowed(&name) {
            skipped.push(raw_name);
            continue;
        }
        let mut b = Vec::new();
        (&mut entry)
            .take(MAX_UPLOAD as u64)
            .read_to_end(&mut b)
            .map_err(|e| (format!("{raw_name}: {e}"), None))?;
        // Архив оборвался посреди файла: крейт tar отдаёт меньше, у Go —
        // `io.ErrUnexpectedEOF`.
        if (b.len() as u64) < entry.size().min(MAX_UPLOAD as u64) {
            return Err((format!("{raw_name}: unexpected EOF"), None));
        }
        files.insert(name, b);
    }
    if files.is_empty() {
        return Err((
            "the archive holds nothing this server recognises".into(),
            Some(skipped).filter(|s| !s.is_empty()),
        ));
    }
    Ok((files, skipped))
}

/// Начало `gzip.NewReader`: десять байт заголовка и его магия.
fn check_gzip_header(b: &[u8]) -> Result<(), &'static str> {
    if b.is_empty() {
        return Err("EOF");
    }
    if b.len() < 10 {
        return Err("unexpected EOF");
    }
    if b[0] != 0x1f || b[1] != 0x8b || b[2] != 8 {
        return Err("gzip: invalid header");
    }
    Ok(())
}

/// `path.Clean`.
fn clean_path(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let rooted = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

/// `backupMemberAllowed`: только имена, которые пишет этот сервер.
fn member_allowed(name: &str) -> bool {
    if matches!(name, MANIFEST | "init.yaml" | "crontab") {
        return true;
    }
    let (dir, base) = match name.rfind('/') {
        Some(i) => (&name[..=i], &name[i + 1..]),
        None => ("", name),
    };
    if base.is_empty() || base == "." || base == ".." {
        return false;
    }
    match dir {
        "temp/" => state_wanted(base),
        "cookie/" => base.ends_with(".json"),
        _ => false,
    }
}

/// `BackupManifest` из архива: `json.Unmarshal` и запись обратно, время — в его
/// собственном смещении.
#[derive(Default)]
struct Manifest {
    kind: String,
    version: String,
    git_sha: String,
    created: ZonedTime,
    credentials: bool,
    files: Option<Vec<String>>,
}
ulov_cron::go_decode_struct!(Manifest, "a backup manifest", {
    "kind" => kind, "version" => version, "gitSha" => git_sha, "created" => created,
    "credentials" => credentials, "files" => files,
});

/// `time.Time` в JSON: RFC 3339 с зоной; смещение сохраняется для записи.
#[derive(Default, Clone, Copy)]
struct ZonedTime(Option<(GoTime, i32)>);

impl GoDecode for ZonedTime {
    fn go_decode<'de, D: Deserializer<'de>>(&mut self, d: D) -> Result<(), D::Error> {
        let raw = Box::<RawValue>::deserialize(d)?;
        let text = raw.get();
        if text == "null" {
            return Ok(());
        }
        let inner = text
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .ok_or_else(|| D::Error::custom("Time.UnmarshalJSON: input is not a JSON string"))?;
        // Строгой проверки RFC 3339 в Go 1.26 нет (см. `synccron::JsonTime`).
        let parsed = gotime::parse_rfc3339_zoned(inner)
            .ok_or_else(|| D::Error::custom(format!("parsing time {text} as RFC 3339")))?;
        self.0 = Some(parsed);
        Ok(())
    }
}

impl ZonedTime {
    fn to_json(self) -> String {
        match self.0 {
            Some((t, offset)) => gotime::format_rfc3339_nano_at(t, offset),
            None => "0001-01-01T00:00:00Z".into(),
        }
    }
}

#[derive(Serialize)]
struct ManifestEcho {
    kind: String,
    version: String,
    #[serde(rename = "gitSha", skip_serializing_if = "String::is_empty")]
    git_sha: String,
    created: String,
    credentials: bool,
    files: Option<Vec<String>>,
}

/// `BackupRestoreReport`.
#[derive(Serialize)]
struct Report {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest: Option<ManifestEcho>,
    restored: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<String>,
    credentials: &'static str,
}

/// `handleAdminBackupRestore`: всё проверяется до первой записи; заменённый
/// файл остаётся рядом как `<имя>.before-restore`.
pub(crate) fn restore(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    if req.method != Method::POST {
        return Response::json_line(405, &json!({"ok": false, "error": "POST only"}))
            .with_header("Allow", "POST");
    }
    let fail = |e: String| Response::json_line(400, &json!({"ok": false, "error": e}));
    let body = match read_uploaded(req) {
        Ok(b) => b,
        Err(e) => {
            // `{"error":…,"ok":false}` с ошибкой байтами, как у `writeJSON`.
            let mut out = String::from("{\"error\":\"");
            gojson::write_bytes(&mut out, &e);
            out.push_str("\",\"ok\":false}\n");
            return Response::json_bytes(400, out.into_bytes());
        }
    };
    let (files, skipped) = match read_archive(&body) {
        Ok(r) => r,
        Err((e, skipped)) => {
            return Response::json_line(400, &json!({"ok": false, "error": e, "skipped": skipped}));
        }
    };
    let mut report = Report {
        ok: false,
        manifest: None,
        restored: None,
        skipped,
        errors: Vec::new(),
        credentials: "kept existing",
    };

    if let Some(mb) = files.get(MANIFEST) {
        let man = match gojson::unmarshal::<Manifest>(mb) {
            Ok(m) => m,
            Err(e) => return fail(format!("unreadable {MANIFEST}: {e}")),
        };
        if man.kind != KIND {
            return fail(format!(
                "this is a {} archive, not {}",
                go_quote(&man.kind),
                go_quote(KIND)
            ));
        }
        if man.credentials {
            report.credentials = "restored from the archive";
        }
        report.manifest = Some(ManifestEcho {
            kind: man.kind,
            version: man.version,
            git_sha: man.git_sha,
            created: man.created.to_json(),
            credentials: man.credentials,
            files: man.files,
        });
    }

    // Сначала проверка, потом запись.
    let new_cfg = files.get("init.yaml").map(|raw| {
        let (cfg, _) = ulov_config::parse(&String::from_utf8_lossy(raw));
        merge_credentials(cfg, &s.config())
    });
    if let Some(raw) = files.get("crontab") {
        let (entries, _) = crontab::parse_entries(raw);
        let errs = crontab::validate(&entries);
        if !errs.is_empty() {
            return Response::json_line(
                400,
                &json!({"ok": false, "error": "crontab in the archive is not usable", "problems": errs}),
            );
        }
        // Строки, которые не разобрались, остаются текстом: файл, где все
        // задания с опечаткой, разобрался бы чисто и не запускал бы ничего.
        if !entries.iter().any(|e| e.is_job()) {
            return fail(
                "the crontab in the archive defines no runnable job; \
                 restoring it would leave nothing scheduled"
                    .into(),
            );
        }
    }

    let mut restored = Vec::new();
    let config_path = s.config_path();
    if let Some(cfg) = &new_cfg {
        let yaml = ulov_config::marshal_yaml(cfg);
        match write_with_backup(&config_path, Path::new("init.yaml"), yaml.as_bytes()) {
            Ok(()) => restored.push("init.yaml".to_string()),
            Err(e) => report.errors.push(format!("init.yaml: {e}")),
        }
    }
    if let Some(raw) = files.get("crontab") {
        let (shown, path) = s.scheduler_file();
        match write_with_backup(&path, Path::new(&shown), raw) {
            Ok(()) => restored.push("crontab".to_string()),
            Err(e) => report.errors.push(format!("crontab: {e}")),
        }
    }
    let data = s.db.data_dir();
    for (name, raw) in &files {
        let (dir, base) = name
            .rsplit_once('/')
            .map_or(("", name.as_str()), |(d, b)| (d, b));
        let dest = match dir {
            "temp" => data.join("temp").join(base),
            "cookie" => data.join("cookie").join(base),
            _ => continue,
        };
        let parent = dest.parent().unwrap_or(Path::new("."));
        if let Err(e) = std::fs::create_dir_all(parent) {
            report
                .errors
                .push(format!("{name}: {}", go_path_error("mkdir", parent, &e)));
            continue;
        }
        match write_with_backup(&dest, &dest, raw) {
            Ok(()) => restored.push(name.clone()),
            Err(e) => report.errors.push(format!("{name}: {e}")),
        }
    }
    restored.sort();
    if !restored.is_empty() {
        report.restored = Some(restored);
    }

    // Процесс — как файл: тот же разбор, что при сохранении из /settings.
    if new_cfg.is_some() {
        match ulov_config::load_config(&config_path) {
            Ok(loaded) => s.update_config(loaded.config),
            Err(e) => report.errors.push(format!(
                "written, but reload failed: {}",
                go_path_error("open", Path::new("init.yaml"), &e)
            )),
        }
    }

    report.ok = report.errors.is_empty();
    tracing::info!(
        "backup: restored {} file(s) from an archive, {} error(s), credentials {}",
        report.restored.as_ref().map_or(0, Vec::len),
        report.errors.len(),
        report.credentials
    );
    let status = if report.ok { 200 } else { 500 };
    match serde_json::to_string(&report) {
        Ok(text) => Response::json_bytes(
            status,
            format!("{}\n", gojson::escape_html(&text)).into_bytes(),
        ),
        Err(e) => Response::json_line(500, &json!({"ok": false, "error": e.to_string()})),
    }
}

/// `readUploadedArchive`: архив телом запроса или единственным файлом формы.
/// Ошибка — байтами (см. `multipart::first_file`).
fn read_uploaded(req: &Request) -> Result<Vec<u8>, Vec<u8>> {
    let ct = req.header("Content-Type");
    if ct.starts_with("multipart/form-data") {
        let file = multipart::first_file(&ct, &req.body)
            .map_err(|e| [&b"unreadable upload: "[..], &e].concat())?
            .ok_or(b"the upload carried no file".to_vec())?;
        return Ok(limited(file, MAX_UPLOAD).to_vec());
    }
    let b = limited(&req.body, MAX_UPLOAD);
    if b.is_empty() {
        return Err(b"the request carried no archive".to_vec());
    }
    Ok(b.to_vec())
}

/// `writeFileWithBackup`: прежнее содержимое — рядом, как `<имя>.before-restore`.
/// `shown` — путь, как его называет Go (от рабочего каталога).
fn write_with_backup(dest: &Path, shown: &Path, body: &[u8]) -> Result<(), String> {
    if dest.exists()
        && let Ok(prev) = std::fs::read(dest)
    {
        let keep = |p: &Path| {
            let mut k = p.as_os_str().to_owned();
            k.push(".before-restore");
            std::path::PathBuf::from(k)
        };
        if let Err(e) = write_atomically(&keep(dest), &keep(shown), &prev) {
            let base = shown.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!("could not preserve the previous {base}: {e}"));
        }
    }
    write_atomically(dest, shown, body)
}

/// `writeFileAtomically`: временный файл рядом, `fsync`, права 0600, `rename`.
fn write_atomically(dest: &Path, shown: &Path, body: &[u8]) -> Result<(), String> {
    let parent = |p: &Path| match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let base = dest.file_name().unwrap_or_default().to_string_lossy();
    let (mut f, tmp, tmp_shown) =
        create_temp(&parent(dest), &parent(shown), &format!("{base}.tmp-"))?;
    let res = f
        .write_all(body)
        .map_err(|e| go_path_error("write", &tmp_shown, &e))
        .and_then(|()| {
            f.sync_all()
                .map_err(|e| go_path_error("sync", &tmp_shown, &e))
        });
    drop(f);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!(
            "rename {} {}: {}",
            tmp_shown.display(),
            shown.display(),
            go_errno_text(&e)
        )
    })
}

/// Разбор `multipart/form-data`, как `Request.ParseMultipartForm`: нужен только
/// первый файл (часть `form-data` с `name` и непустым `filename`).
mod multipart {
    use std::collections::BTreeMap;

    /// `mime.ParseMediaType` без продолжений RFC 2231: тип строчными и
    /// параметры (ключи строчными).
    pub(super) fn parse_media_type(v: &str) -> Option<(String, BTreeMap<String, String>)> {
        let (base, mut rest) = v.split_once(';').map_or((v, ""), |(b, r)| (b, r));
        let media = base.trim().to_ascii_lowercase();
        let ok_media = match media.split_once('/') {
            Some((a, b)) => is_token(a) && is_token(b),
            None => is_token(&media),
        };
        if !ok_media {
            return None;
        }
        let mut params = BTreeMap::new();
        rest = rest.trim_start();
        let mut first = true;
        loop {
            if !first {
                rest = rest.trim_start();
                if rest.is_empty() {
                    break;
                }
                rest = rest.strip_prefix(';')?.trim_start();
            }
            first = false;
            if rest.is_empty() {
                break;
            }
            let klen = rest.find(|c: char| !is_token_char(c)).unwrap_or(rest.len());
            if klen == 0 {
                return None;
            }
            let key = rest[..klen].to_ascii_lowercase();
            rest = rest[klen..].trim_start().strip_prefix('=')?.trim_start();
            let (value, after) = consume_value(rest)?;
            if params.insert(key, value).is_some() {
                return None;
            }
            rest = after;
        }
        Some((media, params))
    }

    fn is_tspecial(c: char) -> bool {
        "()<>@,;:\\\"/[]?=".contains(c)
    }

    fn is_token_char(c: char) -> bool {
        c > ' ' && c < '\x7f' && !is_tspecial(c)
    }

    fn is_token(s: &str) -> bool {
        !s.is_empty() && s.chars().all(is_token_char)
    }

    fn consume_value(v: &str) -> Option<(String, &str)> {
        if let Some(q) = v.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = q.char_indices();
            while let Some((i, c)) = chars.next() {
                match c {
                    '"' => return Some((out, &q[i + 1..])),
                    '\r' | '\n' => return None,
                    '\\' => match q[i + 1..].chars().next() {
                        Some(n) if is_tspecial(n) => {
                            out.push(n);
                            chars.next();
                        }
                        _ => out.push('\\'),
                    },
                    c => out.push(c),
                }
            }
            return None;
        }
        let n = v.find(|c: char| !is_token_char(c)).unwrap_or(v.len());
        if n == 0 {
            return None;
        }
        Some((v[..n].to_string(), &v[n..]))
    }

    /// `multipart.ErrMessageTooLarge`.
    const TOO_LARGE: &str = "multipart: message too large";

    /// `multipartmaxparts` и `multipartmaxheaders` по умолчанию.
    const MAX_PARTS: usize = 1000;
    const MAX_HEADERS: i64 = 10_000;

    /// `peekBufferSize`: буфер `bufio.Reader`, которым `NextPart` читает строки
    /// вне частей; строка длиннее — `bufio: buffer full`.
    const PEEK_BUFFER: usize = 4096;

    /// Первый файл формы (`ParseMultipartForm`): часть `form-data` с `name` и
    /// непустым `filename`; `Ok(None)` — файлов нет. Форма читается до конца,
    /// как `ReadForm`, и ошибка в любой части — ошибка всей формы. Тексты
    /// ошибок — как у Go, байтами: в них бывают строки заголовков как есть, и
    /// в JSON Go пишет каждый негодный байт как `\ufffd`. Ограничения памяти
    /// Go (10 МиБ заголовков, 26 МиБ формы) при теле до 16 МиБ недостижимы и
    /// не проверяются.
    pub(super) fn first_file<'a>(
        content_type: &str,
        body: &'a [u8],
    ) -> Result<Option<&'a [u8]>, Vec<u8>> {
        let Some((media, params)) = parse_media_type(content_type) else {
            return Err("request Content-Type isn't multipart/form-data".into());
        };
        if media != "multipart/form-data" {
            return Err("request Content-Type isn't multipart/form-data".into());
        }
        let Some(boundary) = params.get("boundary") else {
            return Err("no multipart boundary param in Content-Type".into());
        };
        if boundary.is_empty() {
            return Err("multipart: boundary is empty".into());
        }
        let mut r = Reader {
            body,
            pos: 0,
            dash: format!("--{boundary}").into_bytes(),
            nl: b"\r\n",
            parts_read: 0,
        };
        let mut first = None;
        let (mut parts_left, mut headers_left) = (MAX_PARTS, MAX_HEADERS);
        loop {
            if !r.next_part()? {
                return Ok(first);
            }
            let Some((disposition, lines)) = r.headers(headers_left)? else {
                // Обрыв в заголовках у Go — `io.EOF` из `NextPart`, то есть
                // конец формы.
                return Ok(first);
            };
            if parts_left == 0 {
                return Err(TOO_LARGE.into());
            }
            parts_left -= 1;
            let (dtype, dparams) = parse_media_type(&disposition).unwrap_or_default();
            let name = if dtype == "form-data" {
                dparams.get("name").map_or("", String::as_str)
            } else {
                ""
            };
            if name.is_empty() {
                // Часть без имени Go не читает, а дочитывает при переходе к
                // следующей (`Part.Close`), и ошибку обрыва не видит.
                if r.part_body().is_err() {
                    r.pos = r.body.len();
                }
                continue;
            }
            let content = r.part_body()?;
            if dparams.get("filename").is_some_and(|f| !f.is_empty()) {
                headers_left -= lines;
                first.get_or_insert(content);
            }
        }
    }

    /// `multipart.Reader` над телом целиком.
    struct Reader<'a> {
        body: &'a [u8],
        pos: usize,
        dash: Vec<u8>,
        nl: &'static [u8],
        parts_read: usize,
    }

    impl<'a> Reader<'a> {
        /// Строка с `\n` (`ReadSlice('\n')`); `None` у последней — её нет.
        fn line(&mut self) -> (&'a [u8], bool) {
            let rest = &self.body[self.pos..];
            match rest.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    self.pos += i + 1;
                    (&rest[..=i], true)
                }
                None => {
                    self.pos = self.body.len();
                    (rest, false)
                }
            }
        }

        fn is_final(&self, line: &[u8]) -> bool {
            let Some(rest) = line
                .strip_prefix(self.dash.as_slice())
                .and_then(|r| r.strip_prefix(b"--"))
            else {
                return false;
            };
            let rest = skip_lwsp(rest);
            rest.is_empty() || rest == self.nl
        }

        fn is_delimiter(&mut self, line: &[u8]) -> bool {
            let Some(rest) = line.strip_prefix(self.dash.as_slice()) else {
                return false;
            };
            let rest = skip_lwsp(rest);
            if self.parts_read == 0 && rest == b"\n" {
                self.nl = b"\n";
            }
            rest == self.nl
        }

        /// `nextPart`: до строки-границы; `false` — конец формы.
        fn next_part(&mut self) -> Result<bool, Vec<u8>> {
            let mut expect_new = false;
            loop {
                let rest = &self.body[self.pos..];
                let fits = rest
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(rest.len() < PEEK_BUFFER, |i| i < PEEK_BUFFER);
                if !fits {
                    return Err("multipart: NextPart: bufio: buffer full".into());
                }
                let (line, full) = self.line();
                if !full && self.is_final(line) {
                    return Ok(false);
                }
                if !full {
                    return Err("multipart: NextPart: EOF".into());
                }
                if self.is_delimiter(line) {
                    self.parts_read += 1;
                    return Ok(true);
                }
                if self.is_final(line) {
                    return Ok(false);
                }
                let shown = go_quote_bytes(line);
                if expect_new {
                    return Err(format!("multipart: expecting a new Part; got line {shown}").into());
                }
                if self.parts_read == 0 {
                    continue;
                }
                if line == self.nl {
                    expect_new = true;
                    continue;
                }
                return Err(format!("multipart: unexpected line in Next(): {shown}").into());
            }
        }

        /// `textproto.ReadMIMEHeader`: значение `Content-Disposition` (пусто,
        /// если его нет) и число строк заголовков (их больше `max_headers` —
        /// ошибка); `None` — тело кончилось в заголовках.
        fn headers(&mut self, mut max_headers: i64) -> Result<Option<(String, i64)>, Vec<u8>> {
            if matches!(self.body.get(self.pos), Some(b' ' | b'\t')) {
                let (line, _) = self.line();
                let line = trim_eol(line);
                // `readLineSlice(80)`: длиннее — «message too large».
                if line.len() > 80 {
                    return Err(TOO_LARGE.into());
                }
                return Err([b"malformed MIME header initial line: ", line].concat());
            }
            let mut disposition: Option<String> = None;
            let mut lines = 0;
            loop {
                if self.pos >= self.body.len() {
                    return Ok(None);
                }
                let (first, _) = self.line();
                let first = trim_eol(first);
                if first.is_empty() {
                    return Ok(Some((disposition.unwrap_or_default(), lines)));
                }
                if !first.contains(&b':') {
                    return Err(format!(
                        "malformed MIME header: missing colon: {}",
                        go_quote_bytes(first)
                    )
                    .into());
                }
                let mut kv = trim(first).to_vec();
                // Продолжения — строки с пробела или табуляции.
                while matches!(self.body.get(self.pos), Some(b' ' | b'\t')) {
                    let (next, _) = self.line();
                    kv.push(b' ');
                    kv.extend_from_slice(trim(trim_eol(next)));
                }
                let colon = kv.iter().position(|&b| b == b':').unwrap_or(0);
                let (k, v) = (&kv[..colon], &kv[colon + 1..]);
                let valid = !k.is_empty()
                    && k.iter()
                        .all(|&c| c == b' ' || is_token_char(char::from(c)) && c.is_ascii());
                // `validHeaderValueByte`: управляющие байты, кроме табуляции, —
                // ошибка.
                let value_ok = v
                    .iter()
                    .all(|&c| c >= 0x80 || c == b'\t' || (0x20..0x7f).contains(&c));
                if !valid || !value_ok {
                    return Err([&b"malformed MIME header line: "[..], &kv].concat());
                }
                max_headers -= 1;
                if max_headers < 0 {
                    return Err(TOO_LARGE.into());
                }
                lines += 1;
                if disposition.is_none()
                    && !k.contains(&b' ')
                    && k.eq_ignore_ascii_case(b"content-disposition")
                {
                    let v = skip_lwsp(v);
                    disposition = Some(String::from_utf8_lossy(v).into_owned());
                }
            }
        }

        /// Тело части (`scanUntilBoundary`): до `<nl>--граница`, за которой
        /// пробел, табуляция, `\r`, `\n`, `--` или конец; в самом начале тела
        /// граница допускается и без перевода строки.
        fn part_body(&mut self) -> Result<&'a [u8], Vec<u8>> {
            let start = self.pos;
            let rest = &self.body[start..];
            if rest.starts_with(&self.dash) && boundary_ends(&rest[self.dash.len()..]) {
                return Ok(&rest[..0]);
            }
            let delim: Vec<u8> = [self.nl, self.dash.as_slice()].concat();
            let mut from = 0;
            while let Some(i) = find(&rest[from..], &delim) {
                let at = from + i;
                if boundary_ends(&rest[at + delim.len()..]) {
                    self.pos = start + at;
                    return Ok(&rest[..at]);
                }
                from = at + delim.len();
            }
            Err("unexpected EOF".into())
        }
    }

    /// `%q` над байтами: негодный UTF-8 — `\xNN` на каждый байт.
    fn go_quote_bytes(b: &[u8]) -> String {
        let mut out = String::from("\"");
        for chunk in b.utf8_chunks() {
            let q = ulov_config::go_quote(chunk.valid());
            out.push_str(&q[1..q.len() - 1]);
            for byte in chunk.invalid() {
                out.push_str(&format!("\\x{byte:02x}"));
            }
        }
        out.push('"');
        out
    }

    /// `matchAfterPrefix` при всём теле в памяти: `+1`.
    fn boundary_ends(after: &[u8]) -> bool {
        matches!(
            after,
            [] | [b' ' | b'\t' | b'\r' | b'\n', ..] | [b'-', b'-', ..]
        )
    }

    fn trim_eol(line: &[u8]) -> &[u8] {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        line.strip_suffix(b"\r").unwrap_or(line)
    }

    /// `textproto.trim`: пробелы, табуляции, `\r` и `\n` по краям.
    fn trim(mut b: &[u8]) -> &[u8] {
        while let [b' ' | b'\t' | b'\r' | b'\n', rest @ ..] = b {
            b = rest;
        }
        while let [rest @ .., b' ' | b'\t' | b'\r' | b'\n'] = b {
            b = rest;
        }
        b
    }

    fn skip_lwsp(mut b: &[u8]) -> &[u8] {
        while let [b' ' | b'\t', rest @ ..] = b {
            b = rest;
        }
        b
    }

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker<'a>(cfg: &'a Config, name: &str) -> &'a ulov_config::TrackerSettings {
        cfg.trackers.get(name).unwrap()
    }

    /// `stripConfigCredentials` и `mergeConfigCredentials`: вырезанное
    /// возвращается из живого конфига; своё в архиве главнее; прокси другого
    /// числа не сливаются; логин берётся, только если в архиве нет ни имени, ни
    /// пароля.
    #[test]
    fn credentials_strip_and_merge_like_go() {
        let (live, _) = ulov_config::parse(
            "apikey: live\ndevkey: dlive\nglobalproxy:\n  - pattern: a\n    username: lu\n    password: lp\n\
             Rutor:\n  cookie: c=live\nKinozal:\n  login:\n    u: ku\n    p: kp\n",
        );
        let stripped = strip_credentials(live.clone());
        assert_eq!(
            (stripped.api_key.as_str(), stripped.dev_key.as_str()),
            ("", "")
        );
        let p = &stripped.global_proxy[0];
        assert_eq!((p.username.as_str(), p.password.as_str()), ("", ""));
        assert_eq!(tracker(&stripped, "Rutor").cookie, "");
        assert_eq!(tracker(&stripped, "Kinozal").login.u, "");
        assert_eq!(tracker(&stripped, "Kinozal").login.p, "");
        let back = merge_credentials(stripped, &live);
        assert_eq!(
            ulov_config::marshal_yaml(&back),
            ulov_config::marshal_yaml(&live)
        );

        let (own, _) = ulov_config::parse(
            "apikey: own\nglobalproxy:\n  - pattern: a\n    username: ou\nRutor:\n  cookie: c=own\n\
             Kinozal:\n  login:\n    u: ku2\n",
        );
        let m = merge_credentials(own, &live);
        assert_eq!((m.api_key.as_str(), m.dev_key.as_str()), ("own", "dlive"));
        let p = &m.global_proxy[0];
        assert_eq!((p.username.as_str(), p.password.as_str()), ("ou", "lp"));
        assert_eq!(tracker(&m, "Rutor").cookie, "c=own");
        assert_eq!(
            (
                tracker(&m, "Kinozal").login.u.as_str(),
                tracker(&m, "Kinozal").login.p.as_str()
            ),
            ("ku2", "")
        );

        let (two, _) = ulov_config::parse("globalproxy:\n  - pattern: a\n  - pattern: b\n");
        let m = merge_credentials(two, &live);
        assert!(
            m.global_proxy
                .iter()
                .all(|p| p.username.is_empty() && p.password.is_empty())
        );
    }

    #[test]
    fn clean_like_go() {
        for (i, o) in [
            ("", "."),
            ("./crontab", "crontab"),
            ("temp/../init.yaml", "init.yaml"),
            ("../etc/passwd", "../etc/passwd"),
            ("/abs/x", "/abs/x"),
            ("/../x", "/x"),
            ("a//b/./c/", "a/b/c"),
            ("a/../..", ".."),
        ] {
            assert_eq!(clean_path(i), o, "{i}");
        }
    }

    #[test]
    fn members_like_go() {
        for (n, ok) in [
            ("MANIFEST.json", true),
            ("temp/x_taskParse.json", true),
            ("temp/_taskParse.json", true),
            ("temp/stats.json", false),
            ("cookie/a.json", true),
            ("cookie/.json", true),
            ("cookie/sub/a.json", false),
            ("cookie/a.txt", false),
            ("other/a.json", false),
        ] {
            assert_eq!(member_allowed(n), ok, "{n}");
        }
    }

    #[test]
    fn multipart_first_file() {
        let body = b"preamble\r\n--XX\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhi\r\n--XX\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a.tar.gz\"\r\nContent-Type: application/gzip\r\n\r\nDATA\r\n--XXX\r\n--XX--\r\n";
        let got = multipart::first_file("multipart/form-data; boundary=XX", body).unwrap();
        assert_eq!(got, Some(&b"DATA\r\n--XXX"[..]));
        let lf = b"--b\nContent-Disposition: form-data; name=f; filename=x\n\nX\n--b--\n";
        assert_eq!(
            multipart::first_file("multipart/form-data; boundary=b", lf).unwrap(),
            Some(&b"X"[..])
        );
        assert_eq!(
            multipart::first_file("multipart/form-data", lf).unwrap_err(),
            b"no multipart boundary param in Content-Type"
        );
        assert_eq!(
            multipart::first_file("multipart/form-data; boundary=b", b"--b--\r\n").unwrap(),
            None
        );
    }

    /// Имя ровно в 100 байт помещается в поле имени целиком, без NUL и без
    /// префикса; на байт длиннее — делится на префикс и имя.
    #[test]
    fn a_hundred_byte_name_fits() {
        let name = format!("cookie/{}.json", "n".repeat(88));
        assert_eq!(name.len(), 100);
        let mut out = Vec::new();
        write_tar_entry(&mut out, &name, b"x", 0);
        assert_eq!(&out[..100], name.as_bytes());
        assert!(out[345..500].iter().all(|&b| b == 0));
        let longer = format!("cookie/{}.json", "n".repeat(89));
        let mut out = Vec::new();
        write_tar_entry(&mut out, &longer, b"x", 0);
        assert_eq!(&out[345..351], b"cookie");
        assert_eq!(&out[..94], &longer.as_bytes()[7..]);
        assert_eq!(out[94], 0);
    }

    #[test]
    fn ustar_split_like_go() {
        let long = format!("cookie/{}.json", "a".repeat(95));
        assert_eq!(split_ustar_path(&long), Some(("cookie", &long[7..])));
        assert_eq!(split_ustar_path("short"), None);
        assert_eq!(pax_record("path", "x"), "9 path=x\n");
    }
}
