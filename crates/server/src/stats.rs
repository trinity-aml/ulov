//! `/stats/*` (`server/admin.go` и `server/statsmeta.go` jacred-go, кроме
//! `/stats/parsers`) и сводка `Data/temp/stats.json` (`generateStatsFile`,
//! `RunStatsLoop`).
//!
//! «Сегодня» — с местной полуночи. Порядок у Go местами случаен (обход карт и
//! `sort.Slice`); здесь при равенстве записи идут по адресу, трекеры — по имени.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::http::Method;
use serde_json::{Map, Value, json};
use ulov_filedb::Torrent;
use ulov_filedb::gostr::{equal_fold, to_lower};
use ulov_filedb::gotime::{self, GoTime, ZERO};
use ulov_filedb::tracks::the_bad;

use crate::fields::{filedb_time, s_int, s_str, to_string_slice_any};
use crate::gojson::write_string;
use crate::sync::default_int;
use crate::{Request, Response, Server, atoi, first_query};

/// Ответ восстановления после паники (`make` с отрицательной ёмкостью у Go).
fn panic_response() -> Response {
    Response::error(500, r#"{"error":"internal server error"}"#)
}

fn empty_array() -> Response {
    Response::json_bytes(200, b"[]".to_vec())
}

/// `formatLocalDateTime`: UTC с `Z`, до секунды.
fn format_local_date_time(t: GoTime) -> String {
    if t.is_zero() {
        return "0001-01-01T00:00:00Z".into();
    }
    gotime::format_rfc3339_utc(t)
}

type StatsRow = (GoTime, String, Arc<Torrent>);

/// Самые новые первыми, не больше `limit` (0 — все).
fn newest_first(rows: &mut Vec<StatsRow>, limit: i64) {
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    if limit > 0 {
        rows.truncate(limit as usize);
    }
}

/// `collectStatsTorrents`: записи трекера (пусто — всех), новые или обновлённые
/// сегодня, самые новые первыми. Отрицательный лимит — `None`: Go падает на
/// `make([]…, 0, limit)`.
fn collect(
    s: &Server,
    tracker: &str,
    new_today: i64,
    updated_today: i64,
    limit: i64,
) -> Option<Value> {
    if limit < 0 {
        return None;
    }
    let today = gotime::local_midnight_today();
    let mut rows: Vec<StatsRow> = Vec::new();
    for item in s.db.unordered_master_entries() {
        let Ok(bucket) = s.db.open_read_no_cache(&item.key) else {
            continue;
        };
        for t in bucket.into_values().flatten() {
            let name = s_str(t.get("trackerName"));
            if name.trim().is_empty() || (!tracker.is_empty() && !equal_fold(name, tracker)) {
                continue;
            }
            let created = filedb_time(&t, "createTime").0;
            if new_today == 1 && created < today {
                continue;
            }
            if updated_today == 1 && filedb_time(&t, "updateTime").0 < today {
                continue;
            }
            let url = s_str(t.get("url")).to_string();
            rows.push((created, url, t));
        }
        // У трекера бывает полмиллиона раздач: всех сразу в памяти не держим.
        if limit > 0 && rows.len() >= limit.saturating_mul(2).max(1000) as usize {
            newest_first(&mut rows, limit);
        }
    }
    newest_first(&mut rows, limit);
    let out = rows
        .into_iter()
        .map(|(created, _, t)| {
            let mut m = Map::new();
            m.insert(
                "trackerName".into(),
                Value::String(s_str(t.get("trackerName")).to_string()),
            );
            for k in [
                "types",
                "url",
                "title",
                "sid",
                "pir",
                "sizeName",
                "name",
                "originalname",
                "relased",
            ] {
                m.insert(k.into(), t.get(k).cloned().unwrap_or(Value::Null));
            }
            m.insert(
                "createTime".into(),
                Value::String(format_local_date_time(created)),
            );
            m.insert(
                "updateTime".into(),
                Value::String(format_local_date_time(filedb_time(&t, "updateTime").0)),
            );
            m.insert(
                "hasMagnet".into(),
                Value::Bool(!s_str(t.get("magnet")).trim().is_empty()),
            );
            Value::Object(m)
        })
        .collect();
    Some(Value::Array(out))
}

fn list_response(v: Option<Value>) -> Response {
    match v {
        Some(v) => Response::json(200, &v),
        None => panic_response(),
    }
}

/// `limit`, иначе `take`; без них — 200.
fn limit_of(q: &ulov_filedb::gourl::Values) -> i64 {
    default_int(&first_query(q, &["limit", "take"]), 200)
}

/// `/stats/trackers`, `/stats/trackers/<трекер>/<new|updated>`.
pub(crate) fn trackers(s: &Server, req: &Request) -> Response {
    if !s.config().open_stats {
        return empty_array();
    }
    let q = req.query();
    let path = req.path.as_str();
    if path == "/stats/trackers" || path == "/stats/trackers/" {
        return list_response(collect(
            s,
            "",
            atoi(&first_query(&q, &["newtoday", "newToday"])),
            atoi(&first_query(&q, &["updatedtoday", "updatedToday"])),
            limit_of(&q),
        ));
    }
    let prefix = "/stats/trackers/";
    if path.len() >= prefix.len()
        && path.is_char_boundary(prefix.len())
        && equal_fold(&path[..prefix.len()], prefix)
    {
        let parts: Vec<&str> = path[prefix.len()..].trim_matches('/').split('/').collect();
        if parts.len() == 2 {
            let limit = limit_of(&q);
            match to_lower(parts[1].trim()).as_str() {
                "new" => return list_response(collect(s, parts[0], 1, 0, limit)),
                "updated" => return list_response(collect(s, parts[0], 0, 1, limit)),
                _ => {}
            }
        }
    }
    Response::not_found()
}

/// `/stats/torrents`: без трекера — `stats.json` как есть, с трекером — записи.
pub(crate) fn torrents(s: &Server, req: &Request) -> Response {
    if !s.config().open_stats {
        return empty_array();
    }
    let q = req.query();
    let tracker = q.get("trackerName").trim().to_string();
    if tracker.is_empty() {
        return match std::fs::read(s.db.data_dir().join("temp").join("stats.json")) {
            Ok(b) => Response::json_bytes(200, b),
            Err(_) => empty_array(),
        };
    }
    list_response(collect(
        s,
        &tracker,
        atoi(&first_query(&q, &["newtoday", "newToday"])),
        atoi(&first_query(&q, &["updatedtoday", "updatedToday"])),
        limit_of(&q),
    ))
}

/// Файлы, возраст которых показывает `/stats/meta`, и что из них читается.
const ARTEFACTS: [(&str, &str); 4] = [
    ("stats.json", "/stats/torrents, /stats and the stats page"),
    ("tracker_runs.json", "/stats/parsers and the /trackers page"),
    (
        "cf_auto.json",
        "/admin/cf-domains and the route column on /trackers",
    ),
    (
        "tracker_runs.json.tmp",
        "a leftover temp file; its presence means a write was interrupted",
    ),
];

/// Текст ошибки `os.Stat`, как `PathError.Error()` (`stat <путь>: <errno>`).
fn stat_error(path: &std::path::Path, e: &std::io::Error) -> String {
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or(&text);
    let mut chars = text.chars();
    let text = match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => String::new(),
    };
    format!("stat {}: {text}", path.display())
}

/// `/stats/meta`: время и размер файлов, из которых строится статистика.
pub(crate) fn meta(s: &Server, req: &Request) -> Response {
    if req.method != Method::GET {
        return Response::json_line(405, &json!({"error": "GET only"})).with_header("Allow", "GET");
    }
    let dir = s.db.data_dir().join("temp");
    let now = GoTime::now();
    let mut out = String::from(r#"{"files":["#);
    for (i, (file, serves)) in ARTEFACTS.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(r#"{"name":"#);
        write_string(&mut out, file);
        let path = dir.join(file);
        let mut error = String::new();
        match std::fs::metadata(&path) {
            Ok(md) => {
                let modified = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(ZERO, |d| {
                        GoTime::from_unix(d.as_secs() as i64, i64::from(d.subsec_nanos()))
                    });
                out.push_str(r#","exists":true,"modifiedAt":"#);
                write_string(&mut out, &gotime::format_rfc3339_utc(modified));
                let age = ((now.unix_nanos() - modified.unix_nanos()) as f64 / 1e9) as i64;
                if age != 0 {
                    out.push_str(&format!(r#","ageSeconds":{age}"#));
                }
                if md.len() != 0 {
                    out.push_str(&format!(r#","bytes":{}"#, md.len()));
                }
            }
            Err(e) => {
                out.push_str(r#","exists":false"#);
                if e.kind() != std::io::ErrorKind::NotFound {
                    error = stat_error(&path, &e);
                }
            }
        }
        out.push_str(r#","serves":"#);
        write_string(&mut out, serves);
        if !error.is_empty() {
            out.push_str(r#","error":"#);
            write_string(&mut out, &error);
        }
        out.push('}');
    }
    out.push_str(r#"],"lastupdatedb":"#);
    write_string(&mut out, &s.db.last_update_db());
    out.push_str(r#","now":"#);
    write_string(&mut out, &gotime::format_rfc3339_utc(now));
    let minutes = s.config().time_stats_update;
    if minutes > 0 {
        out.push_str(&format!(r#","statsRefreshMinutes":{minutes}"#));
    }
    out.push_str("}\n");
    Response::json_bytes(200, out.into_bytes())
}

/// `/stats/refresh`: пересчитать `stats.json` в фоне.
pub(crate) fn refresh(s: &Arc<Server>, req: &Request) -> Response {
    if req.method != Method::GET {
        return Response::new(405);
    }
    s.background(generate_stats_file);
    Response::json_line(200, &json!({"status": "ok"}))
}

struct TrackerStat {
    /// Самый поздний `createTime` и его смещение (дата пишется в нём).
    last_new: (GoTime, i32),
    new_tor: i64,
    update: i64,
    check: i64,
    all: i64,
    confirm: i64,
    wait: i64,
    skip: i64,
}

/// `generateStatsFile`: по каждому трекеру — число раздач, новые, обновлённые и
/// проверенные сегодня, дата последней новой и разбор дорожек (ffprobe).
pub fn generate_stats_file(s: &Server) {
    if !s.config().open_stats {
        return;
    }
    let start = Instant::now();
    let today = gotime::local_midnight_today();
    let mut trackers: BTreeMap<String, TrackerStat> = BTreeMap::new();
    for item in s.db.unordered_master_entries() {
        if s.stopping.load(Ordering::SeqCst) {
            return;
        }
        let Ok(bucket) = s.db.open_read_no_cache(&item.key) else {
            continue;
        };
        for t in bucket.into_values().flatten() {
            let name = s_str(t.get("trackerName")).trim().to_string();
            if name.is_empty() {
                continue;
            }
            let st = trackers.entry(name).or_insert(TrackerStat {
                last_new: (ZERO, 0),
                new_tor: 0,
                update: 0,
                check: 0,
                all: 0,
                confirm: 0,
                wait: 0,
                skip: 0,
            });
            st.all += 1;
            let created = filedb_time(&t, "createTime");
            let updated = filedb_time(&t, "updateTime").0;
            let checked = filedb_time(&t, "checkTime").0;
            if created.0 > st.last_new.0 {
                st.last_new = created;
            }
            if created.0 >= today {
                st.new_tor += 1;
            }
            if updated >= today {
                st.update += 1;
            }
            if !checked.is_zero() && checked >= today {
                st.check += 1;
            }
            let magnet = s_str(t.get("magnet")).trim().to_string();
            let types = to_string_slice_any(t.get("types")).unwrap_or_default();
            if !magnet.is_empty() && !the_bad(&types) {
                if s_int(t.get("ffprobe_tryingdata")) >= 3 {
                    st.skip += 1;
                } else if t.get("ffprobe").is_some_and(|v| !v.is_null())
                    || s.tracks.get_by_magnet(&magnet, Some(&types)).is_some()
                {
                    st.confirm += 1;
                } else {
                    st.wait += 1;
                }
            }
        }
    }
    let mut entries: Vec<(&String, &TrackerStat)> = trackers.iter().collect();
    entries.sort_by_key(|e| std::cmp::Reverse(e.1.all));
    let data = marshal_indent(&entries);
    let path = s.db.data_dir().join("temp").join("stats.json");
    if let Err(e) = std::fs::write(&path, data) {
        tracing::warn!("stats: write error: {e}");
        return;
    }
    tracing::info!(
        "stats: generated in {}ms, trackers={}",
        start.elapsed().as_millis(),
        trackers.len()
    );
}

/// `json.MarshalIndent(entries, "", "  ")`.
fn marshal_indent(entries: &[(&String, &TrackerStat)]) -> String {
    if entries.is_empty() {
        return "[]".into();
    }
    let mut out = String::from("[\n");
    for (i, (name, st)) in entries.iter().enumerate() {
        let (t, offset) = st.last_new;
        let last = if t.is_zero() {
            String::new()
        } else {
            let local = GoTime::from_unix(
                (t.unix_nanos().div_euclid(1_000_000_000)) as i64 + i64::from(offset),
                0,
            );
            let (y, m, d) = gotime::utc_date(local);
            format!("{d:02}.{m:02}.{y:04}")
        };
        out.push_str("  {\n    \"trackerName\": ");
        write_string(&mut out, name);
        out.push_str(",\n    \"lastnewtor\": ");
        write_string(&mut out, &last);
        out.push_str(&format!(
            ",\n    \"newtor\": {},\n    \"update\": {},\n    \"check\": {},\n    \"alltorrents\": {},\n    \"tracks\": {{\n      \"wait\": {},\n      \"confirm\": {},\n      \"skip\": {}\n    }}\n  }}",
            st.new_tor, st.update, st.check, st.all, st.wait, st.confirm, st.skip
        ));
        out.push_str(if i + 1 < entries.len() { ",\n" } else { "\n" });
    }
    out.push(']');
    out
}

/// `RunStatsLoop`: `stats.json` через 30 с после запуска, затем раз в
/// `timeStatsUpdate` минут (0 — 60); отрицательное значение выключает пересчёт.
pub async fn run_stats_loop(server: Arc<Server>, mut stop: tokio::sync::watch::Receiver<bool>) {
    let minutes = server.config().time_stats_update;
    if minutes < 0 {
        return;
    }
    let minutes = if minutes == 0 { 60 } else { minutes };
    let interval = Duration::from_secs(u64::try_from(minutes).unwrap_or(60).saturating_mul(60));
    tokio::select! {
        _ = stop.changed() => return,
        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
    }
    let generate = |s: Arc<Server>| async move {
        let _ = tokio::task::spawn_blocking(move || generate_stats_file(&s)).await;
    };
    generate(server.clone()).await;
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = tick.tick() => generate(server.clone()).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indent_like_go() {
        let name = "a<b".to_string();
        let st = TrackerStat {
            last_new: (
                gotime::parse_rfc3339_strict("2099-01-01T01:00:00+03:00").unwrap(),
                10_800,
            ),
            new_tor: 1,
            update: 2,
            check: 3,
            all: 4,
            confirm: 5,
            wait: 6,
            skip: 7,
        };
        assert_eq!(marshal_indent(&[]), "[]");
        assert_eq!(
            marshal_indent(&[(&name, &st)]),
            "[\n  {\n    \"trackerName\": \"a\\u003cb\",\n    \"lastnewtor\": \"01.01.2099\",\n    \"newtor\": 1,\n    \"update\": 2,\n    \"check\": 3,\n    \"alltorrents\": 4,\n    \"tracks\": {\n      \"wait\": 6,\n      \"confirm\": 5,\n      \"skip\": 7\n    }\n  }\n]"
        );
    }

    #[test]
    fn limits_like_go() {
        let l = |q: &str| limit_of(&ulov_filedb::gourl::parse_query(q));
        assert_eq!(l(""), 200);
        assert_eq!(l("limit=abc"), 200);
        assert_eq!(l("limit=0"), 0);
        assert_eq!(l("take=5"), 5);
        assert_eq!(l("limit=&take=7"), 7);
        assert_eq!(l("limit=%203%20"), 3);
    }

    #[test]
    fn stat_errors_like_go() {
        let e = std::io::Error::from_raw_os_error(13);
        assert_eq!(
            stat_error(std::path::Path::new("Data/temp/x"), &e),
            "stat Data/temp/x: permission denied"
        );
    }
}
