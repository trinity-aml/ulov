//! `/admin/config`, `/admin/scheduler`, `/admin/cf-domains`: порт обработчиков
//! из `server/admin.go` и `server/server.go` jacred-go.

use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use axum::http::Method;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Map, Value, json};
use ulov_cron::gojson;
use ulov_filedb::GoTime;
use ulov_filedb::gotime;

use crate::crontab::{self, Entry};
use crate::{Request, Response, Server};

/// `isLocalRequest`: петля, link-local и частные сети. Прослойка пускает к
/// `/admin/*` ещё более узкий круг, так что отказ здесь — только без адреса.
pub(crate) fn is_local_request(req: &Request) -> bool {
    match req.remote {
        Some(IpAddr::V4(v4)) => v4.is_loopback() || v4.is_link_local() || v4.is_private(),
        Some(IpAddr::V6(v6)) => {
            v6.is_loopback() || (v6.segments()[0] & 0xffc0) == 0xfe80 || v6.is_unique_local()
        }
        None => false,
    }
}

pub(crate) fn bad_ip() -> Response {
    Response::json_line(403, &json!({"badip": true}))
}

fn fail(status: u16, error: impl Into<String>) -> Response {
    Response::json_line(status, &json!({"ok": false, "error": error.into()}))
}

fn not_allowed(allow: &'static str, error: &str) -> Response {
    fail(405, error).with_header("Allow", allow)
}

/// Тело запроса, как его прочитал бы `io.LimitReader(r.Body, limit)`.
pub(crate) fn limited(body: &[u8], limit: usize) -> &[u8] {
    &body[..body.len().min(limit)]
}

/// `handleAdminConfig`: GET — конфиг, POST — сохранение.
pub(crate) fn config(s: &Server, req: &Request) -> Response {
    match req.method {
        Method::GET => config_get(s, req),
        Method::POST => config_save(s, req),
        _ => not_allowed("GET, POST", "GET/POST only"),
    }
}

/// `handleAdminConfigGet`: `json.MarshalIndent(cfg, "", "  ")` без перевода
/// строки в конце.
fn config_get(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    match serde_json::to_string_pretty(&*s.config()) {
        Ok(text) => Response::json_bytes(200, gojson::escape_html(&text).into_bytes()),
        Err(e) => fail(500, e.to_string()),
    }
}

/// `handleAdminConfigSave`: JSON поверх текущего конфига, запись `init.yaml`
/// через временный файл и перечитывание тем же разбором, что при запуске.
fn config_save(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let mut cur = (*s.config()).clone();
    if let Err(e) = cur.overlay_json(limited(&req.body, 2 << 20)) {
        return fail(400, format!("invalid JSON: {e}"));
    }
    let yaml = ulov_config::marshal_yaml(&cur);
    let path = s.config_path();
    let shown = Path::new("init.yaml");
    if let Err(e) = write_temp_then_rename(
        s.work_dir(),
        "init.yaml.tmp-",
        yaml.as_bytes(),
        &path,
        shown,
    ) {
        return fail(500, e);
    }
    match ulov_config::load_config(&path) {
        Ok(loaded) => {
            for w in &loaded.warnings {
                tracing::warn!("config: {w}");
            }
            s.update_config(loaded.config);
            Response::json_line(200, &json!({"ok": true}))
        }
        Err(e) => fail(
            500,
            format!(
                "saved but reload failed: {}",
                crontab::go_path_error("open", shown, &e)
            ),
        ),
    }
}

/// `os.CreateTemp(".", prefix+"*")` в рабочем каталоге, запись и `os.Rename`
/// на `dest`. Ошибки — текстом Go, с путями от рабочего каталога (`shown`).
fn write_temp_then_rename(
    dir: &Path,
    prefix: &str,
    body: &[u8],
    dest: &Path,
    shown: &Path,
) -> Result<(), String> {
    let (mut f, tmp, tmp_shown) = create_temp(dir, Path::new("."), prefix)?;
    let res = f
        .write_all(body)
        .map_err(|e| crontab::go_path_error("write", &tmp_shown, &e));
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
            crontab::go_errno_text(&e)
        )
    })
}

/// `os.CreateTemp`: `<dir>/<prefix><случайное число>`, права 0600, без
/// перезаписи существующего. Возвращает путь на диске и путь, как его назвал
/// бы Go (`shown_dir` вместо `dir`).
pub(crate) fn create_temp(
    dir: &Path,
    shown_dir: &Path,
    prefix: &str,
) -> Result<(File, PathBuf, PathBuf), String> {
    use ulov_config::UnixMode;
    let state = RandomState::new();
    let mut last = None;
    for i in 0..10_000u64 {
        let name = format!("{prefix}{}", state.hash_one((SystemTime::now(), i)) as u32);
        let path = dir.join(&name);
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .unix_mode(0o600)
            .open(&path)
        {
            Ok(f) => return Ok((f, path, shown_dir.join(name))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => {
                last = Some(e);
                break;
            }
        }
    }
    let e = last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists));
    Err(format!(
        "createtemp {}*: {}",
        shown_dir.join(prefix).display(),
        crontab::go_errno_text(&e)
    ))
}

/// `handleAdminScheduler`: файл расписания читается и пишется независимо от
/// того, включён ли встроенный планировщик.
pub(crate) fn scheduler(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    match req.method {
        Method::GET => scheduler_get(s),
        Method::POST => scheduler_save(s, req),
        _ => not_allowed("GET, POST", "GET or POST only"),
    }
}

fn scheduler_get(s: &Server) -> Response {
    let (shown, path) = s.scheduler_file();
    let enabled = s.config().scheduler;
    let (entries, warnings) = match crontab::read_file(&path, Path::new(&shown)) {
        Ok(r) => r,
        Err(e) => {
            return Response::json_line(
                200,
                &json!({"ok": false, "enabled": enabled, "path": shown, "error": e, "entries": []}),
            );
        }
    };
    // Счётчики — у работающего планировщика, по тому же ключу, что у его
    // заданий; выключен — их нет. Из одинаковых заданий — последнее.
    let mut counters = std::collections::HashMap::new();
    if enabled && let Some(sched) = s.scheduler() {
        for j in sched.jobs() {
            let key = format!(
                "{}\0{}",
                j["spec"].as_str().unwrap_or(""),
                j["url"].as_str().unwrap_or("")
            );
            counters.insert(key, j);
        }
    }
    let (now, tz) = (Timestamp::now(), TimeZone::system());
    let rows: Vec<Value> = entries
        .iter()
        .map(|e| {
            let mut row = Map::new();
            row.insert("line".into(), json!(e.line));
            row.insert("kind".into(), json!(e.kind));
            if !e.is_job() {
                row.insert("text".into(), json!(e.text));
                return Value::Object(row);
            }
            row.insert("spec".into(), json!(e.spec));
            row.insert("url".into(), json!(e.url));
            row.insert("flags".into(), json!(e.flags));
            row.insert("disabled".into(), json!(e.disabled));
            if !e.disabled
                && let Some(next) = crontab::next_run(&e.spec, now, &tz)
            {
                row.insert("nextRun".into(), json!(format_local_rfc3339(next, &tz)));
            }
            let spec = e.spec.split_whitespace().collect::<Vec<_>>().join(" ");
            if let Some(c) = counters.get(&format!("{spec}\0{}", e.url)) {
                for k in ["runs", "skipped", "running"] {
                    row.insert(k.into(), c[k].clone());
                }
            }
            Value::Object(row)
        })
        .collect();
    let warnings = if warnings.is_empty() {
        Value::Null
    } else {
        json!(warnings)
    };
    Response::json_line(
        200,
        &json!({"ok": true, "enabled": enabled, "path": shown, "entries": rows, "warnings": warnings}),
    )
}

/// `time.Time.Format(time.RFC3339)` в зоне `tz`.
fn format_local_rfc3339(t: Timestamp, tz: &TimeZone) -> String {
    let offset = tz.to_offset(t).seconds();
    gotime::format_rfc3339_nano_at(GoTime::from_unix(t.as_second(), 0), offset)
}

/// Тело `POST /admin/scheduler`.
#[derive(Default)]
struct SchedulePayload {
    entries: Vec<Entry>,
}
ulov_cron::go_decode_struct!(SchedulePayload, "a schedule", { "entries" => entries });

fn scheduler_save(s: &Server, req: &Request) -> Response {
    let payload = match gojson::unmarshal::<SchedulePayload>(limited(&req.body, 1 << 20)) {
        Ok(p) => p,
        Err(e) => return fail(400, format!("invalid JSON: {e}")),
    };
    if payload.entries.is_empty() {
        // Пустой файл молча выключил бы все задания.
        return fail(
            400,
            "refusing to write an empty schedule; disable jobs individually instead",
        );
    }
    let errs = crontab::validate(&payload.entries);
    if !errs.is_empty() {
        return Response::json_line(
            400,
            &json!({"ok": false, "error": errs.join("; "), "errors": errs}),
        );
    }
    let (shown, path) = s.scheduler_file();
    if let Err(e) = crontab::write(&path, Path::new(&shown), &payload.entries) {
        return fail(500, e);
    }
    Response::json_line(
        200,
        &json!({"ok": true, "path": shown, "applied": s.config().scheduler}),
    )
}

/// `handleAdminCFDomains`: реестр доменов за Cloudflare. GET — список,
/// DELETE — очистка (с `?domain=` — одного домена).
pub(crate) fn cf_domains(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let cf = s.cf_auto();
    match req.method {
        Method::GET => {
            let snap = cf.map(|c| c.snapshot()).unwrap_or_default();
            let now = SystemTime::now();
            let rows: Vec<Value> = snap
                .iter()
                .map(|(domain, t)| {
                    let detected = go_time(*t);
                    json!({
                        "domain": domain,
                        "detected": gotime::format_rfc3339_utc(detected),
                        "ageHours": hours_since(*t, now),
                    })
                })
                .collect();
            Response::json_line(
                200,
                &json!({"ok": true, "count": rows.len(), "domains": rows}),
            )
        }
        Method::DELETE => {
            let domain = req.query().get("domain");
            let removed = cf.map_or(0, |c| c.clear(domain.trim()));
            Response::json_line(200, &json!({"ok": true, "removed": removed}))
        }
        _ => not_allowed("GET, DELETE", "GET/DELETE only"),
    }
}

fn go_time(t: SystemTime) -> GoTime {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => GoTime::from_unix(d.as_secs() as i64, i64::from(d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            let (mut secs, mut nanos) = (-(d.as_secs() as i64), d.subsec_nanos());
            if nanos > 0 {
                secs -= 1;
                nanos = 1_000_000_000 - nanos;
            }
            GoTime::from_unix(secs, i64::from(nanos))
        }
    }
}

/// `int(time.Since(t).Hours())`: часы с отбрасыванием дроби к нулю.
fn hours_since(t: SystemTime, now: SystemTime) -> i64 {
    let nanos: i128 = match now.duration_since(t) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    (nanos / 3_600_000_000_000) as i64
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// `time.RFC3339` в местной зоне: смещение момента, без долей секунды.
    #[test]
    fn next_run_is_local_rfc3339() {
        let tz = TimeZone::get("Asia/Jerusalem").unwrap();
        let t: Timestamp = "2026-03-27T00:00:00.5Z".parse().unwrap();
        assert_eq!(format_local_rfc3339(t, &tz), "2026-03-27T03:00:00+03:00");
        let t: Timestamp = "2026-12-23T10:15:00Z".parse().unwrap();
        assert_eq!(format_local_rfc3339(t, &tz), "2026-12-23T12:15:00+02:00");
        assert_eq!(
            format_local_rfc3339(t, &TimeZone::UTC),
            "2026-12-23T10:15:00Z"
        );
    }

    #[test]
    fn hours_truncate_toward_zero() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let ago = now - Duration::from_secs(3600 * 2 + 1800);
        assert_eq!(hours_since(ago, now), 2);
        let ahead = now + Duration::from_secs(3600 + 1800);
        assert_eq!(hours_since(ahead, now), -1);
    }

    #[test]
    fn local_addresses_like_go() {
        let local = |ip: &str| {
            let req = Request::from_target(
                Method::GET,
                "/admin/config",
                Default::default(),
                Some(ip.parse().unwrap()),
            )
            .unwrap();
            is_local_request(&req)
        };
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.31.0.1",
            "192.168.1.5",
            "169.254.1.1",
            "::1",
            "fe80::1",
            "febf::1",
            "fd00::1",
        ] {
            assert!(local(ip), "{ip}");
        }
        for ip in ["8.8.8.8", "172.32.0.1", "fec0::1", "2001:db8::1"] {
            assert!(!local(ip), "{ip}");
        }
    }
}
