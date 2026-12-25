//! `/sync/*` — отдача базы другим экземплярам Ulov (`server/admin.go`
//! jacred-go: `handleSyncConf`, `handleSyncFdb`, `handleSyncFdbTorrents`,
//! `handleSyncTorrents`, `handleSyncTracks`, `handleSyncTracksCheck`).
//!
//! Все ответы — `writeCanonicalJSON`, у которого строки ответа (`[]map[string]any`)
//! проходят через `json.Marshal` и `json.Unmarshal`: числа выходят как float64,
//! а время индекса — строкой RFC 3339. Время индекса здесь всегда в UTC, у Go — в
//! том смещении, в каком оно записано.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use ulov_filedb::Torrent;
use ulov_filedb::gostr::equal_fold;
use ulov_filedb::gotime;
use ulov_filedb::md5_hex;

use crate::fields::{enrich_with_tracks, filedb_time, s_str, to_string_slice_any};
use crate::{Request, Response, Server, atoi, first_query, parse_bool};

/// `/sync/conf`: что умеет этот сервер (`writeJSONOrdered`, ключи по порядку).
pub fn conf() -> Response {
    Response::json_bytes(200, br#"{"fbd":true,"spidr":true,"version":2}"#.to_vec())
}

/// `/sync/tracks` и `/sync/tracks/check`: в Go не реализованы — голый 404
/// без тела и `Content-Type`.
pub fn tracks() -> Response {
    Response::new(404)
}

fn empty_array() -> Response {
    Response::json_bytes(200, b"[]".to_vec())
}

/// `/sync/fdb`: бакеты целиком по порядку индекса, с фильтром по подстроке
/// ключа. Параметры C#-версии (`q`, `Key`, `take` без `limit`) — пустой ответ.
pub fn fdb(s: &Server, req: &Request) -> Response {
    if !s.config().open_sync {
        return empty_array();
    }
    let q = req.query();
    if !q.get("q").trim().is_empty()
        || !q.get("Key").trim().is_empty()
        || (!q.get("take").trim().is_empty() && q.get("limit").trim().is_empty())
    {
        return empty_array();
    }
    let keyq = q.get("key").trim().to_string();
    let mut limit = default_int(&first_query(&q, &["limit", "take"]), 20);
    if limit <= 0 {
        limit = 20;
    }
    let mut out = Vec::new();
    for item in s.db.ordered_master_entries().iter() {
        if !keyq.is_empty() && !item.key.contains(&keyq) {
            continue;
        }
        let Ok(bucket) = s.db.open_read(&item.key) else {
            continue;
        };
        let value: Map<String, Value> = bucket
            .into_iter()
            .map(|(k, t)| {
                (
                    k,
                    t.map_or(Value::Null, |t| Value::Object(Arc::unwrap_or_clone(t))),
                )
            })
            .collect();
        out.push(json!({
            "Key": item.key,
            "updateTime": gotime::format_rfc3339_nano(item.value.update_time),
            "fileTime": item.value.file_time,
            "path": format!("Data/fdb/{}", key_path(&item.key)),
            "value": value,
        }));
        if out.len() as i64 >= limit {
            break;
        }
    }
    Response::json(200, &Value::Array(out))
}

fn empty_collections() -> Response {
    Response::json(200, &json!({"collections": [], "nextread": false}))
}

/// `/sync/fdb/torrents`: бакеты, записанные после `time` (FILETIME), с
/// записями разрешённых трекеров. С `spidr` (и у записей, обновлённых раньше
/// `start`) — только `sid`, `pir` и `url`. Обход останавливается на бакете,
/// перед которым прочитано больше `take` записей (`nextread`).
pub fn fdb_torrents(s: &Server, req: &Request) -> Response {
    let q = req.query();
    if !q.get("fileTime").trim().is_empty()
        || !q.get("startTime").trim().is_empty()
        || !q.get("spider").trim().is_empty()
        || (!q.get("take").trim().is_empty() && q.get("limit").trim().is_empty())
    {
        return empty_collections();
    }
    let ft = gotime::normalize_file_time(atoi(&first_query(&q, &["time", "fileTime"])));
    let start_raw = first_query(&q, &["start", "startTime"]);
    let mut start = atoi(&start_raw);
    if start == 0 && start_raw.trim().is_empty() {
        start = -1;
    }
    let spidr = parse_bool(&first_query(&q, &["spidr", "spider"]));
    let cfg = s.config();
    if !cfg.open_sync || ft == 0 {
        return empty_collections();
    }
    let mut take = default_int(&first_query(&q, &["take", "limit"]), 2000);
    if take <= 0 {
        take = 2000;
    }

    let mut nextread = false;
    let mut countread: i64 = 0;
    let mut collections = Vec::new();
    for item in s.db.ordered_master_entries().iter() {
        if item.value.file_time <= ft {
            continue;
        }
        if countread > take {
            nextread = true;
            break;
        }
        let Ok(bucket) = s.db.open_read_no_cache(&item.key) else {
            continue;
        };
        let mut torrents = Map::new();
        for (k, t) in bucket {
            let Some(t) = t else { continue };
            if !tracker_allowed_by_config(&cfg.disable_trackers, s_str(t.get("trackerName"))) {
                continue;
            }
            let updated = gotime::to_file_time_utc(filedb_time(&t, "updateTime").0);
            let row = if spidr || (start != -1 && start > updated) {
                let field = |name: &str| t.get(name).cloned().unwrap_or(Value::Null);
                json!({"sid": field("sid"), "pir": field("pir"), "url": field("url")})
            } else {
                Value::Object(sync_torrent(s, t))
            };
            torrents.insert(k, row);
            countread += 1;
        }
        if torrents.is_empty() {
            continue;
        }
        collections.push(json!({
            "Key": item.key,
            "Value": {
                "time": gotime::format_rfc3339_nano(item.value.update_time),
                "fileTime": gotime::sync_file_time(gotime::normalize_file_time(item.value.file_time)),
                "torrents": torrents,
            },
        }));
    }
    Response::json(
        200,
        &json!({
            "nextread": nextread,
            "countread": countread,
            "take": take,
            "collections": collections,
        }),
    )
}

/// `/sync/torrents` (первая версия протокола, `opensync_v1`): до `take`
/// записей из бакетов после `time`, по трекеру, затем по названию и ключу.
pub fn torrents(s: &Server, req: &Request) -> Response {
    let q = req.query();
    let ft = gotime::normalize_file_time(atoi(&first_query(&q, &["time", "fileTime"])));
    let cfg = s.config();
    if !cfg.open_sync_v1 || ft == 0 {
        return Response::json_line(200, &json!([]));
    }
    let mut take = default_int(&first_query(&q, &["take", "limit"]), 2000);
    if take <= 0 {
        take = 2000;
    }
    let tracker = first_query(&q, &["trackerName", "tracker"]);
    let mut rows: Vec<(String, Torrent)> = Vec::new();
    'buckets: for item in s.db.ordered_master_entries().iter() {
        if item.value.file_time <= ft {
            continue;
        }
        let Ok(bucket) = s.db.open_read_no_cache(&item.key) else {
            continue;
        };
        for (k, t) in bucket {
            let Some(t) = t else { continue };
            let name = s_str(t.get("trackerName"));
            if !tracker_allowed_by_config(&cfg.disable_trackers, name) {
                continue;
            }
            if !tracker.is_empty() && !equal_fold(name, &tracker) {
                continue;
            }
            let mut cp = sync_torrent(s, t);
            cp.insert(
                "updateTime".into(),
                Value::String(gotime::format_rfc3339_nano(item.value.update_time)),
            );
            rows.push((k, cp));
            if rows.len() as i64 >= take {
                break 'buckets;
            }
        }
    }
    // sort.SliceStable: по первому непустому из трекера, названия и ключа.
    let order = |(k, t): &(String, Torrent)| {
        first_non_empty(&[s_str(t.get("trackerName")), s_str(t.get("title")), k])
    };
    rows.sort_by(|a, b| order(a).cmp(&order(b)).then_with(|| a.0.cmp(&b.0)));
    let torrents: Vec<Value> = rows
        .into_iter()
        .map(|(k, t)| json!({"key": k, "value": t}))
        .collect();
    Response::json(200, &json!({"take": take, "torrents": torrents}))
}

/// `normalizeSyncTorrent(enrichTorrentWithTracks(cloneMap(t)))`.
fn sync_torrent(s: &Server, t: Arc<Torrent>) -> Torrent {
    let mut t = Arc::unwrap_or_clone(t);
    enrich_with_tracks(&mut t, &s.tracks);
    if let Some(v) = t.get("languages") {
        let mut langs = to_string_slice_any(Some(v)).unwrap_or_default();
        langs.sort();
        langs.dedup();
        t.insert(
            "languages".into(),
            Value::Array(langs.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(Value::Number(n)) = t.get("size")
        && let Some(f) = n.as_f64()
    {
        t.insert("size".into(), Value::from(go_int64(f)));
    }
    t
}

/// `int64(f)` в Go на amd64: дробь отбрасывается, а значение вне диапазона
/// (и NaN) даёт `MinInt64`, а не насыщение, как `as i64` в Rust.
fn go_int64(f: f64) -> i64 {
    // [-2⁶³, 2⁶³): обе границы точно представимы во float64.
    const LIMIT: f64 = -(i64::MIN as f64);
    if (-LIMIT..LIMIT).contains(&f) {
        f as i64
    } else {
        i64::MIN
    }
}

/// `trackerAllowedByConfig`: имя не в `disable_trackers` (с обрезкой пробелов
/// с обеих сторон). В отличие от поиска, `synctrackers` здесь не смотрится.
fn tracker_allowed_by_config(disabled: &[String], tracker: &str) -> bool {
    !disabled
        .iter()
        .any(|d| equal_fold(d.trim(), tracker.trim()))
}

/// `filedbKeyPath`: путь бакета всегда в два уровня, как `md5[:2]/md5[2:]`,
/// какой бы ни был `fdbPathLevels`.
fn key_path(key: &str) -> String {
    let h = md5_hex(key);
    format!("{}/{}", &h[..2], &h[2..])
}

/// `defaultInt`: `strconv.Atoi`, пусто или ошибка (и переполнение) — `def`.
pub(crate) fn default_int(s: &str, def: i64) -> i64 {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return def;
    }
    s.parse::<i64>().unwrap_or(def)
}

/// `firstNonEmpty`: первое непустое после обрезки пробелов.
fn first_non_empty(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int64_conversion_like_go_on_amd64() {
        assert_eq!(go_int64(1.25e-7), 0);
        assert_eq!(go_int64(-4.7), -4);
        assert_eq!(go_int64(1.5e9), 1_500_000_000);
        assert_eq!(go_int64(1e21), i64::MIN);
        assert_eq!(go_int64(-1e21), i64::MIN);
        // 2⁶³ − 1 во float64 — уже 2⁶³: вне диапазона. −2⁶³ — внутри.
        assert_eq!(go_int64(2f64.powi(63)), i64::MIN);
        assert_eq!(go_int64(-(2f64.powi(63))), i64::MIN);
        assert_eq!(go_int64(2f64.powi(62)), 1 << 62);
        assert_eq!(go_int64(f64::NAN), i64::MIN);
    }

    #[test]
    fn default_int_like_go() {
        assert_eq!(default_int("", 20), 20);
        assert_eq!(default_int("+5", 20), 5);
        assert_eq!(default_int("-0", 20), 0);
        assert_eq!(default_int("5x", 20), 20);
        assert_eq!(default_int("+", 20), 20);
        assert_eq!(default_int("99999999999999999999", 20), 20);
        assert_eq!(default_int("-9223372036854775808", 20), i64::MIN);
    }

    #[test]
    fn key_path_has_two_levels() {
        assert_eq!(key_path("матрица:the matrix").len(), 33);
        assert_eq!(&key_path("a")[2..3], "/");
    }
}
