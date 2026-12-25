//! `/dev/*` — служебные операции над базой: порт обработчиков `handleDev*` из
//! `server/admin.go` jacred-go. Доступ — как у всех локальных путей (прослойка
//! пускает только локальные и частные адреса, при `devkey` — с ключом); большая
//! часть обработчиков ещё и сама отвечает 403 `{"badip":true}` не локальному.
//!
//! Обходы самой базы — в `ulov-filedb` (`maintenance.rs`). Ключи обходятся по
//! порядку, записи бакета — по адресу; у Go это обход карт.
//!
//! Осознанные отличия от Go:
//! - Обход бакета идёт по снимку адресов. Go переименовывает записи прямо во
//!   время `range` по карте, и в бакете больше чем из 8 записей переименованная
//!   запись может встретиться в том же обходе снова: `fixkinozalurls`,
//!   `fixselezenurls` и `fixanimelayerduplicates` тогда удаляют её как дубль
//!   самой себя (замер: из 20 записей kinozal с `http://` теряется до 11).
//! - Пара `http://…` и `https://…` одной раздачи animelayer в бакете у Go
//!   пропадает целиком; здесь остаётся та, что новее.
//! - Перенос записи в другой бакет — после того, как замок ключа отпущен. Go
//!   держит его, и если оба ключа в одной группе замков (а у `removebucket` с
//!   переносом в тот же ключ — всегда), процесс зависает.
//! - Запись без поля `url` переносится под адресом, под которым лежала; Go её
//!   теряет.
//! - `fixknabennames` строит название без хвоста « | трекер» и дописывает его
//!   один раз; Go дописывает хвост к названию, в котором он уже есть, и каждое
//!   выполнение удлиняет названия всех раздач knaben.
//! - `updatedetails` считает озвучки и языки заново у всех записей. Go у записи,
//!   которая уже обработана, обновляет только размер.
//! - `testfetch` не показывает значения куки: в `cookiePreview` — только имена.

use std::sync::Arc;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::LazyLock;
use ulov_cron::goregex::re;
use ulov_cron::{bitru, gojson as cron_json, knaben};
use ulov_filedb::gourl::Url;
use ulov_filedb::{
    Bucket, GoTime, Torrent, gostr, gotime, name_to_hash, recompute_voices, search_name,
    torrent_time, update_full_details,
};

use crate::admin::{bad_ip, is_local_request};
use crate::fields::{s_int, s_str};
use crate::{Request, Response, Server, gojson};

static BTIH: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)urn:btih:([a-fA-F0-9]{40})"));
static ANIMELAYER_ID: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)/([a-fA-F0-9]+)(?:[/?]|$)"));
static KINOZAL_ID: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[?&]id=(\d+)"));
static SELEZEN_ID: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)/relizy-ot-selezen/(\d+)-"));
static KNABEN_SUFFIX: LazyLock<Regex> = LazyLock::new(|| re(r"\s+\|\s+[^|]+$"));

const TESTFETCH_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

fn now_text() -> String {
    gotime::format_rfc3339_nano(GoTime::now())
}

/// `defaultInt`: пусто или не число (`strconv.Atoi`, переполнение — тоже) — `def`.
fn default_int(s: &str, def: i64) -> i64 {
    let s = s.trim();
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return def;
    }
    s.parse().unwrap_or(def)
}

/// `firstQuery`: первое непустое после обрезки значение.
fn first_query(req: &Request, keys: &[&str]) -> String {
    let q = req.query();
    keys.iter()
        .map(|k| q.get(k).trim().to_owned())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// `strconv.ParseBool` с отброшенной ошибкой.
fn parse_bool(v: &str) -> bool {
    matches!(v, "1" | "t" | "T" | "TRUE" | "true" | "True")
}

/// `firstNonEmpty`: первое непустое после обрезки, обрезанным.
fn first_non_empty(vals: &[&str]) -> String {
    vals.iter()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .unwrap_or("")
        .to_owned()
}

/// Объект JSON из готовых значений, ключи — по порядку (как у карты в Go).
fn obj(mut pairs: Vec<(&str, String)>) -> String {
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::from("{");
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        gojson::write_string(&mut out, k);
        out.push(':');
        out.push_str(v);
    }
    out.push('}');
    out
}

/// Структуры Go: поля по порядку объявления.
fn structs<T: Serialize + ?Sized>(v: &T) -> String {
    cron_json::escape_html(&serde_json::to_string(v).unwrap_or_else(|_| "null".into()))
}

fn val(v: Value) -> String {
    gojson::canonical(&v)
}

fn json_line_raw(status: u16, body: String) -> Response {
    Response::json_bytes(status, format!("{body}\n").into_bytes())
}

/// Сколько изменённых бакетов массовый обход держит в памяти.
const REWRITE_PORTION: usize = 500;

/// Обход всех бакетов под замком их ключа: `f` меняет бакет и говорит, менялся
/// ли он; изменённый сохраняется со временем «сейчас». Затем — запись на диск.
fn rewrite_buckets(s: &Server, mut f: impl FnMut(&str, &mut Bucket) -> bool) {
    for key in s.db.sorted_master_keys() {
        let Ok((mut bucket, guard)) = s.db.open_read_or_empty_locked(&key) else {
            continue;
        };
        if f(&key, &mut bucket) {
            s.db.save_bucket_locked(&guard, &key, bucket, GoTime::now());
        }
        drop(guard);
        flush_portion(s);
    }
    let _ = s.db.save_changes_to_file_now();
}

/// Пишет изменённые бакеты на диск порциями. Go держит их в памяти до следующей
/// записи, а обходит он быстрее, чем пишет: на базе в 593 тысячи бакетов
/// `updatedetails` занимал больше 16 ГБ. Замок ключа к этому моменту отпущен:
/// запись берёт замки сама.
fn flush_portion(s: &Server) {
    if s.db.dirty_count() >= REWRITE_PORTION {
        s.db.flush_dirty_buckets();
    }
}

/// Убирает записи `null`; были ли такие.
fn drop_nulls(bucket: &mut Bucket) -> bool {
    let before = bucket.len();
    bucket.retain(|_, t| t.is_some());
    bucket.len() != before
}

/// Перенос записей в другие бакеты: каждая уже убрана из прежнего.
type Migrations = Vec<(String, Arc<Torrent>, String)>;

/// Как [`rewrite_buckets`], но `f` ещё и отдаёт записи для переноса (адрес,
/// запись, новый ключ): они убираются из бакета, а переносятся после того, как
/// замок отпущен.
fn rewrite_with_migrations(
    s: &Server,
    mut f: impl FnMut(&str, &mut Bucket, &mut Migrations) -> bool,
) -> usize {
    let mut migrated = 0;
    for key in s.db.sorted_master_keys() {
        let Ok((mut bucket, guard)) = s.db.open_read_or_empty_locked(&key) else {
            continue;
        };
        let mut moves = Migrations::new();
        let mut changed = f(&key, &mut bucket, &mut moves);
        for (url, _, _) in &moves {
            bucket.remove(url);
            changed = true;
        }
        if changed {
            s.db.save_bucket_locked(&guard, &key, bucket, GoTime::now());
        }
        drop(guard);
        for (url, t, new_key) in moves {
            let _ = s.db.migrate_torrent_to_new_key(t, &url, &new_key);
            migrated += 1;
        }
        flush_portion(s);
    }
    let _ = s.db.save_changes_to_file_now();
    migrated
}

/// Новый ключ годен для переноса.
fn moves_to(new_key: &str, key: &str) -> bool {
    !new_key.is_empty() && new_key != key && new_key.contains(':')
}

// ------------------------------------------------------------ поиск и отчёты

pub(crate) fn find_corrupt(s: &Server, req: &Request) -> Response {
    let n = default_int(&first_query(req, &["sampleSize", "sample", "limit"]), 20);
    Response::json(200, &s.db.find_corrupt(n))
}

pub(crate) fn find_empty_search_fields(s: &Server, req: &Request) -> Response {
    let n = default_int(&first_query(req, &["sampleSize", "sample", "limit"]), 20);
    Response::json(200, &s.db.find_empty_search_fields(n))
}

pub(crate) fn find_duplicate_keys(s: &Server, req: &Request) -> Response {
    let raw = req.query().get("excludeNumeric");
    let exclude = raw.trim().is_empty() || parse_bool(raw.trim());
    let tracker = first_query(req, &["tracker", "trackerName"]);
    Response::json(200, &s.db.find_duplicate_keys(&tracker, exclude))
}

pub(crate) fn remove_null_values(s: &Server, _req: &Request) -> Response {
    match s.db.remove_null_values() {
        Ok((removed, affected)) => Response::json_line(
            200,
            &json!({"ok": true, "removed": removed, "affectedFiles": affected}),
        ),
        Err(e) => Response::json_line(500, &json!({"ok": false, "error": e.to_string()})),
    }
}

/// `handleDevRestoreBucket`: без параметров — отчёт о нечитаемых бакетах и
/// снимках, где они есть; `all=1` — восстановить все; `key=` — один;
/// `date=ДД-ММ-ГГГГ` — из этого снимка; `dry=1` — только отчёт.
pub(crate) fn restore_bucket(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let q = req.query();
    let key = q.get("key").trim().to_owned();
    let date = q.get("date").trim().to_owned();
    let all = parse_bool(&q.get("all"));
    let dry = parse_bool(&q.get("dry"));

    if !key.is_empty() {
        if !key.contains(':') {
            return Response::json_line(
                400,
                &json!({"error": "key must be name:originalname, as /dev/findcorrupt prints it"}),
            );
        }
        let candidates = s.db.snapshots_for_key(&key);
        if dry {
            return json_line_raw(
                200,
                obj(vec![
                    ("ok", "true".into()),
                    ("key", val(json!(key))),
                    ("snapshots", structs(&candidates)),
                ]),
            );
        }
        return match s.db.restore_bucket_from_snapshot(&key, &date) {
            Ok(picked) => {
                tracing::info!(
                    "filedb: restored bucket {key} from snapshot {} ({} records)",
                    picked.date,
                    picked.records
                );
                Response::json_line(
                    200,
                    &json!({"ok": true, "key": key, "restoredFrom": picked.date, "records": picked.records}),
                )
            }
            Err(e) => json_line_raw(
                500,
                obj(vec![
                    ("ok", "false".into()),
                    ("key", val(json!(key))),
                    ("error", val(json!(e))),
                    ("snapshots", structs(&candidates)),
                ]),
            ),
        };
    }

    let damaged = s.db.unreadable_keys();
    if !all || dry {
        let report: Vec<String> = damaged
            .iter()
            .map(|k| {
                obj(vec![
                    ("key", val(json!(k))),
                    ("snapshots", structs(&s.db.snapshots_for_key(k))),
                ])
            })
            .collect();
        return json_line_raw(
            200,
            obj(vec![
                ("ok", "true".into()),
                ("unreadable", damaged.len().to_string()),
                ("damaged", format!("[{}]", report.join(","))),
                (
                    "hint",
                    val(json!("add all=1 to restore them, or key=<fdbKey> for one")),
                ),
            ]),
        );
    }
    if damaged.is_empty() {
        return Response::json_line(
            200,
            &json!({"ok": true, "unreadable": 0, "restored": 0, "results": []}),
        );
    }
    let results = s.db.restore_all_unreadable(&date);
    let restored = results.iter().filter(|r| r.restored).count();
    for r in &results {
        if r.restored {
            tracing::info!(
                "filedb: restored bucket {} from snapshot {} ({} records)",
                r.key,
                r.restored_from,
                r.records
            );
        } else {
            tracing::warn!("filedb: could not restore bucket {}: {}", r.key, r.error);
        }
    }
    let status = if restored < results.len() { 500 } else { 200 };
    json_line_raw(
        status,
        obj(vec![
            ("ok", (restored == results.len()).to_string()),
            ("unreadable", results.len().to_string()),
            ("restored", restored.to_string()),
            ("failed", (results.len() - restored).to_string()),
            ("results", structs(&results)),
        ]),
    )
}

// ------------------------------------------------------------ пересчёт полей

/// `recomputeSizeBytes`: «1,5 GB» → байты; единицы MB, GB, TB (и МБ, ГБ, ТБ).
fn recompute_size_bytes(size_name: &str) -> i64 {
    let s = size_name.replace(',', ".");
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 2 {
        return 0;
    }
    let mut value = go_parse_float(parts[0]);
    if value == 0.0 {
        return 0;
    }
    match gostr::to_lower(parts[1]).as_str() {
        "gb" | "гб" => value *= 1024.0,
        "tb" | "тб" => value *= 1_048_576.0,
        "mb" | "мб" => {}
        _ => return 0,
    }
    ulov_filedb::go_float_to_int(value * 1_048_576.0)
}

/// `toInt64Any`: число — `int64(float64)`, строка — `strconv.ParseInt` после
/// обрезки пробелов (ошибка — 0, переполнение — предел), остальное — 0.
fn to_int64_any(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => ulov_filedb::go_float_to_int(n.as_f64().unwrap_or(0.0)),
        Some(Value::String(s)) => go_parse_int(s.trim()),
        _ => 0,
    }
}

/// `strconv.ParseInt(s, 10, 64)` с отброшенной ошибкой: неверная запись — 0,
/// переполнение — `MaxInt64` или `MinInt64`.
fn go_parse_int(s: &str) -> i64 {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    let mut v: i128 = 0;
    for b in digits.bytes() {
        v = (v * 10 + i128::from(b - b'0')).min(1 << 64);
    }
    let v = if neg { -v } else { v };
    v.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// `strconv.ParseFloat` с отброшенной ошибкой: при переполнении — ±Inf, как у Go.
/// Шестнадцатеричную запись (`0x1p-2`) Go берёт, здесь она — 0: в `sizeName` её
/// не бывает.
fn go_parse_float(s: &str) -> f64 {
    s.parse().unwrap_or(0.0)
}

pub(crate) fn update_size(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let mut updated = 0usize;
    rewrite_buckets(s, |_, bucket| {
        let mut changed = drop_nulls(bucket);
        for t in bucket.values_mut().flatten() {
            let size = recompute_size_bytes(s_str(t.get("sizeName")));
            if to_int64_any(t.get("size")) != size {
                let t = Arc::make_mut(t);
                t.insert("size".into(), json!(size));
                t.insert("updateTime".into(), json!(now_text()));
                changed = true;
                updated += 1;
            }
        }
        changed
    });
    Response::json_line(200, &json!({"ok": true, "updated": updated}))
}

pub(crate) fn update_search_name(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let mut updated = 0usize;
    rewrite_buckets(s, |_, bucket| {
        let mut changed = drop_nulls(bucket);
        for t in bucket.values_mut().flatten() {
            let t = Arc::make_mut(t);
            let title = s_str(t.get("title")).trim().to_owned();
            let mut name = s_str(t.get("name")).trim().to_owned();
            let mut original = s_str(t.get("originalname")).trim().to_owned();
            if name.is_empty() {
                name = first_non_empty(&[&title, &original]);
                t.insert("name".into(), json!(name));
            }
            if original.is_empty() {
                original = first_non_empty(&[&title, &name]);
                t.insert("originalname".into(), json!(original));
            }
            let (sn, so) = (search_name(&name), search_name(&original));
            if s_str(t.get("_sn")) != sn || s_str(t.get("_so")) != so {
                t.insert("_sn".into(), json!(sn));
                t.insert("_so".into(), json!(so));
                t.insert("updateTime".into(), json!(now_text()));
                changed = true;
                updated += 1;
            }
        }
        changed
    });
    Response::json_line(200, &json!({"ok": true, "updated": updated}))
}

pub(crate) fn reset_check_time(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let day_ago = GoTime::now().unix_nanos() - 86_400 * 1_000_000_000;
    let yesterday = gotime::format_rfc3339_nano(GoTime::from_unix(
        day_ago.div_euclid(1_000_000_000) as i64,
        day_ago.rem_euclid(1_000_000_000) as i64,
    ));
    rewrite_buckets(s, |_, bucket| {
        let mut changed = drop_nulls(bucket);
        for t in bucket.values_mut().flatten() {
            Arc::make_mut(t).insert("checkTime".into(), json!(yesterday));
            changed = true;
        }
        changed
    });
    Response::json_line(200, &json!({"ok": true}))
}

pub(crate) fn update_details(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let mut updated = 0usize;
    rewrite_buckets(s, |_, bucket| {
        let mut changed = drop_nulls(bucket);
        for t in bucket.values_mut().flatten() {
            let before = Arc::clone(t);
            let t = Arc::make_mut(t);
            update_full_details(t, Some(s.tracks.as_ref()));
            // У обработанной записи меняется только размер. Так и в Go, а в
            // C#-оригинале заново считается всё, и старые записи получают
            // озвучки по словарю. Качество остаётся прежним: часть парсеров
            // берёт его не из названия.
            recompute_voices(t, Some(s.tracks.as_ref()));
            // Отличие от Go: запись, в которой ничего не поменялось, остаётся как
            // есть. Иначе вся база получала бы время «сейчас», и клиенты `/sync`
            // качали бы её заново.
            if *t == *before {
                continue;
            }
            t.insert("updateTime".into(), json!(now_text()));
            changed = true;
            updated += 1;
        }
        changed
    });
    Response::json_line(200, &json!({"ok": true, "updated": updated}))
}

// ------------------------------------------------------------ имена и перенос

pub(crate) fn fix_knaben_names(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let (mut processed, mut updated) = (0usize, 0usize);
    let migrated = rewrite_with_migrations(s, |key, bucket, moves| {
        let mut changed = drop_nulls(bucket);
        for (url, t) in bucket.iter_mut() {
            let Some(t) = t else { continue };
            if s_str(t.get("trackerName")) != "knaben" {
                continue;
            }
            processed += 1;
            let source = first_non_empty(&[s_str(t.get("title")), s_str(t.get("name"))]);
            if source.is_empty() {
                continue;
            }
            let (new_name, new_relased) = knaben::parse_name_and_year(&source);
            if new_name.is_empty() {
                continue;
            }
            let suffix = KNABEN_SUFFIX.find(&source).map_or("", |m| m.as_str());
            let base = &source[..source.len() - suffix.len()];
            let new_title = knaben::build_title_for_filedb(base.trim_end_matches(' ')) + suffix;
            let name_changed =
                new_name != s_str(t.get("name")) || new_name != s_str(t.get("originalname"));
            let relased_changed = new_relased != s_int(t.get("relased"));
            let title_changed = new_title != s_str(t.get("title"));
            if !name_changed && !relased_changed && !title_changed {
                continue;
            }
            let record = Arc::make_mut(t);
            record.insert("name".into(), json!(new_name));
            record.insert("originalname".into(), json!(new_name));
            record.insert("relased".into(), json!(new_relased));
            record.insert("title".into(), json!(new_title));
            record.insert("_sn".into(), json!(search_name(&new_name)));
            record.insert("_so".into(), json!(search_name(&new_name)));
            changed = true;
            updated += 1;
            let new_key = name_to_hash(&new_name, &new_name);
            if moves_to(&new_key, key) {
                moves.push((url.clone(), t.clone(), new_key));
            }
        }
        changed
    });
    Response::json_line(
        200,
        &json!({"ok": true, "processed": processed, "updated": updated, "migrated": migrated}),
    )
}

pub(crate) fn fix_bitru_names(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let (mut processed, mut updated) = (0usize, 0usize);
    let migrated = rewrite_with_migrations(s, |key, bucket, moves| {
        let mut changed = drop_nulls(bucket);
        for (url, t) in bucket.iter_mut() {
            let Some(t) = t else { continue };
            if s_str(t.get("trackerName")) != "bitru" {
                continue;
            }
            processed += 1;
            let name = s_str(t.get("name")).trim().to_owned();
            let orig = s_str(t.get("originalname")).trim().to_owned();
            let mut new_name = bitru::clean_title_for_search(&name).trim().to_owned();
            let mut new_orig = bitru::clean_title_for_search(&orig).trim().to_owned();
            if new_name.is_empty() {
                new_name.clone_from(&name);
            }
            if new_orig.is_empty() {
                new_orig.clone_from(&orig);
            }
            if new_orig.is_empty() {
                new_orig.clone_from(&new_name);
            }
            if new_name == name && new_orig == orig {
                continue;
            }
            let record = Arc::make_mut(t);
            record.insert("name".into(), json!(new_name));
            record.insert("originalname".into(), json!(new_orig));
            record.insert("_sn".into(), json!(search_name(&new_name)));
            record.insert("_so".into(), json!(search_name(&new_orig)));
            changed = true;
            updated += 1;
            let new_key = name_to_hash(&new_name, &new_orig);
            if moves_to(&new_key, key) {
                moves.push((url.clone(), t.clone(), new_key));
            }
        }
        changed
    });
    Response::json_line(
        200,
        &json!({"ok": true, "processed": processed, "updated": updated, "migrated": migrated}),
    )
}

pub(crate) fn fix_empty_search_fields(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let (mut sn_fixed, mut so_fixed) = (0usize, 0usize);
    let migrated = rewrite_with_migrations(s, |key, bucket, moves| {
        let mut changed = drop_nulls(bucket);
        for (url, t) in bucket.iter_mut() {
            let Some(t) = t else { continue };
            if s_str(t.get("_sn")).trim().is_empty() {
                let name = first_non_empty(&[s_str(t.get("name")), s_str(t.get("title"))]);
                if !name.is_empty() {
                    Arc::make_mut(t).insert("_sn".into(), json!(search_name(&name)));
                    sn_fixed += 1;
                    changed = true;
                }
            }
            if s_str(t.get("_so")).trim().is_empty() {
                let orig = first_non_empty(&[
                    s_str(t.get("originalname")),
                    s_str(t.get("name")),
                    s_str(t.get("title")),
                ]);
                if !orig.is_empty() {
                    Arc::make_mut(t).insert("_so".into(), json!(search_name(&orig)));
                    so_fixed += 1;
                    changed = true;
                }
            }
            let new_key = name_to_hash(s_str(t.get("name")), s_str(t.get("originalname")));
            if moves_to(&new_key, key) {
                moves.push((url.clone(), t.clone(), new_key));
            }
        }
        changed
    });
    Response::json_line(
        200,
        &json!({"ok": true, "snFixed": sn_fixed, "soFixed": so_fixed, "migrated": migrated}),
    )
}

/// `handleDevRemoveBucket`: убирает бакет; с `migrateName` и
/// `migrateOriginalname` — переносит его записи под новые имена.
pub(crate) fn remove_bucket(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let q = req.query();
    let key = q.get("key").trim().to_owned();
    if key.is_empty() || !key.contains(':') {
        return Response::json_line(
            400,
            &json!({"error": "key required, format: name:originalname"}),
        );
    }
    let migrate_name = q.get("migrateName").trim().to_owned();
    let migrate_orig = q.get("migrateOriginalname").trim().to_owned();
    let do_migrate = !migrate_name.is_empty() && !migrate_orig.is_empty();
    let new_key = if do_migrate {
        name_to_hash(&migrate_name, &migrate_orig)
    } else {
        String::new()
    };
    let (bucket, guard) = match s.db.open_read_or_empty_locked(&key) {
        Ok(x) => x,
        Err(e) => {
            return Response::json_line(500, &json!({"error": ulov_filedb::go_bucket_error(&e)}));
        }
    };
    let (mut removed, mut moves) = (0usize, Vec::new());
    for (url, t) in bucket {
        match t {
            Some(mut t) if do_migrate => {
                let record = Arc::make_mut(&mut t);
                record.insert("name".into(), json!(migrate_name));
                record.insert("originalname".into(), json!(migrate_orig));
                record.insert("_sn".into(), json!(search_name(&migrate_name)));
                record.insert("_so".into(), json!(search_name(&migrate_orig)));
                moves.push((url, t));
            }
            _ => removed += 1,
        }
    }
    s.db.save_bucket_locked(&guard, &key, Bucket::new(), GoTime::now());
    drop(guard);
    let migrated = moves.len();
    for (url, t) in moves {
        let _ = s.db.migrate_torrent_to_new_key(t, &url, &new_key);
    }
    let _ = s.db.save_changes_to_file_now();
    let mut resp = json!({"ok": true, "key": key, "removed": removed, "migrated": migrated});
    if do_migrate {
        resp["newKey"] = json!(new_key);
    }
    Response::json_line(200, &resp)
}

// ------------------------------------------------------------ адреса раздач

pub(crate) fn migrate_aniliberty_urls(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let (mut processed, mut total_updated, mut skipped) = (0usize, 0usize, 0usize);
    let mut errors: Vec<String> = Vec::new();
    rewrite_buckets(s, |_, bucket| {
        let mut updates = Vec::new();
        for (url, t) in bucket.iter() {
            let Some(t) = t else { continue };
            if s_str(t.get("trackerName")) != "aniliberty" {
                continue;
            }
            processed += 1;
            if url.contains("?hash=") {
                skipped += 1;
                continue;
            }
            let Some(hash) = BTIH
                .captures(s_str(t.get("magnet")))
                .map(|c| c[1].to_owned())
            else {
                errors.push(format!("no hash for: {url}"));
                continue;
            };
            let sep = if url.contains('?') { '&' } else { '?' };
            updates.push((url.clone(), format!("{url}{sep}hash={hash}")));
        }
        for (old, new) in &updates {
            if let Some(Some(mut t)) = bucket.remove(old) {
                Arc::make_mut(&mut t).insert("url".into(), json!(new));
                bucket.insert(new.clone(), Some(t));
                total_updated += 1;
            }
        }
        !updates.is_empty()
    });
    let mut resp = json!({
        "ok": true,
        "totalProcessed": processed,
        "totalUpdated": total_updated,
        "totalSkipped": skipped,
        "totalErrors": errors.len(),
    });
    if !errors.is_empty() {
        errors.truncate(10);
        resp["errors"] = json!(errors);
    }
    Response::json_line(200, &resp)
}

pub(crate) fn remove_duplicate_aniliberty(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    // Хеш → (ключ бакета, адрес, updateTime).
    let mut groups: std::collections::BTreeMap<String, Vec<(String, String, GoTime)>> =
        Default::default();
    for key in s.db.sorted_master_keys() {
        let Ok(bucket) = s.db.open_read_or_empty(&key) else {
            continue;
        };
        for (url, t) in &bucket {
            let Some(t) = t else { continue };
            if s_str(t.get("trackerName")) != "aniliberty" {
                continue;
            }
            let Some(c) = BTIH.captures(s_str(t.get("magnet"))) else {
                continue;
            };
            groups.entry(c[1].to_lowercase()).or_default().push((
                key.to_string(),
                url.clone(),
                torrent_time(t, "updateTime"),
            ));
        }
    }
    let mut removed = 0usize;
    for (_, mut group) in groups {
        if group.len() <= 1 {
            continue;
        }
        // Новые первыми; при равном времени — по адресу.
        group.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
        for (key, url, _) in group.into_iter().skip(1) {
            let Ok((mut bucket, guard)) = s.db.open_read_or_empty_locked(&key) else {
                continue;
            };
            if bucket.remove(&url).is_some() {
                s.db.save_bucket_locked(&guard, &key, bucket, GoTime::now());
                removed += 1;
            }
        }
    }
    let _ = s.db.save_changes_to_file_now();
    Response::json_line(200, &json!({"ok": true, "totalRemoved": removed}))
}

/// Записи одного трекера в бакете с одинаковым номером: остаётся самая новая
/// по `updateTime` (при равном — первая по адресу; у Go — случайная).
fn dedupe_by_id(
    bucket: &mut Bucket,
    entries: Vec<(String, Arc<Torrent>)>,
    id: &Regex,
    lowercase: bool,
) -> usize {
    let mut groups: std::collections::BTreeMap<String, Vec<(String, Arc<Torrent>)>> =
        Default::default();
    for (url, t) in entries {
        if let Some(c) = id.captures(&url) {
            let k = if lowercase {
                c[1].to_lowercase()
            } else {
                c[1].to_owned()
            };
            groups.entry(k).or_default().push((url, t));
        }
    }
    let mut removed = 0;
    for (_, mut group) in groups {
        if group.len() <= 1 {
            let (url, t) = group.remove(0);
            bucket.insert(url, Some(t));
            continue;
        }
        group.sort_by(|a, b| {
            torrent_time(&b.1, "updateTime").cmp(&torrent_time(&a.1, "updateTime"))
        });
        let (keep_url, keep) = group.remove(0);
        for (url, _) in group {
            bucket.remove(&url);
            removed += 1;
        }
        bucket.insert(keep_url, Some(keep));
    }
    removed
}

pub(crate) fn fix_animelayer_duplicates(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let (mut fixed, mut removed) = (0usize, 0usize);
    rewrite_buckets(s, |_, bucket| {
        let mut changed = false;
        let mut entries = Vec::new();
        let urls: Vec<String> = bucket.keys().cloned().collect();
        for url in urls {
            let Some(Some(t)) = bucket.get(&url) else {
                continue;
            };
            if s_str(t.get("trackerName")) != "animelayer" {
                continue;
            }
            let mut t = t.clone();
            let new_url = match url.strip_prefix("http://") {
                Some(rest) => format!("https://{rest}"),
                None => url.clone(),
            };
            if new_url != url {
                // Go кладёт её поверх записи с тем же адресом, а затем удаляет
                // обе как дубли; здесь пара решается ниже, по времени.
                bucket.remove(&url);
                Arc::make_mut(&mut t).insert("url".into(), json!(new_url));
                if !ANIMELAYER_ID.is_match(&new_url) {
                    bucket.insert(new_url.clone(), Some(t.clone()));
                }
                fixed += 1;
                changed = true;
            }
            entries.push((new_url, t));
        }
        let n = dedupe_by_id(bucket, entries, &ANIMELAYER_ID, true);
        removed += n;
        changed || n > 0
    });
    Response::json_line(
        200,
        &json!({"ok": true, "urlsFixed": fixed, "duplicatesRemoved": removed}),
    )
}

/// Общая часть `fixkinozalurls` и `fixselezenurls`: новый адрес от `rewrite`;
/// если он уже занят, прежняя запись удаляется как дубль.
fn fix_urls(s: &Server, tracker: &str, id: &Regex, rewrite: impl Fn(&str) -> String) -> Response {
    let (mut fixed, mut removed) = (0usize, 0usize);
    rewrite_buckets(s, |_, bucket| {
        let mut changed = false;
        let mut entries = Vec::new();
        let urls: Vec<String> = bucket.keys().cloned().collect();
        for url in urls {
            let Some(Some(t)) = bucket.get(&url) else {
                continue;
            };
            if s_str(t.get("trackerName")) != tracker {
                continue;
            }
            let mut t = t.clone();
            let new_url = rewrite(&url);
            if new_url != url {
                bucket.remove(&url);
                changed = true;
                if bucket.contains_key(&new_url) {
                    removed += 1;
                    continue;
                }
                Arc::make_mut(&mut t).insert("url".into(), json!(new_url));
                bucket.insert(new_url.clone(), Some(t.clone()));
                fixed += 1;
            }
            entries.push((new_url, t));
        }
        let n = dedupe_by_id(bucket, entries, id, false);
        removed += n;
        changed || n > 0
    });
    Response::json_line(
        200,
        &json!({"ok": true, "urlsFixed": fixed, "duplicatesRemoved": removed}),
    )
}

fn https(url: &str) -> String {
    match url.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_owned(),
    }
}

pub(crate) fn fix_kinozal_urls(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    fix_urls(s, "kinozal", &KINOZAL_ID, https)
}

pub(crate) fn fix_selezen_urls(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let host = s.config().trackers.selezen.host.clone();
    let target = match Url::parse(&host) {
        Ok(u) if !host.is_empty() && !u.host.is_empty() => {
            String::from_utf8_lossy(&u.host).into_owned()
        }
        _ => "selezen.top".to_owned(),
    };
    fix_urls(s, "selezen", &SELEZEN_ID, |url| match Url::parse(url) {
        Ok(mut u) if !u.host.is_empty() && u.host != target.as_bytes() => {
            u.scheme = "https".into();
            u.host = target.as_bytes().to_vec();
            u.to_string()
        }
        _ => https(url),
    })
}

pub(crate) fn migrate_viruseproject_urls(s: &Server, req: &Request) -> Response {
    if !is_local_request(req) {
        return bad_ip();
    }
    let (mut migrated, mut dropped) = (0usize, 0usize);
    rewrite_buckets(s, |_, bucket| {
        let mut changed = false;
        let urls: Vec<String> = bucket.keys().cloned().collect();
        for url in urls {
            let Some(Some(t)) = bucket.get(&url) else {
                continue;
            };
            if s_str(t.get("trackerName")) != "viruseproject" {
                continue;
            }
            let Some(idx) = url.find("?q=") else { continue };
            let new_url = format!("{}#{}", &url[..idx], &url[idx + 1..]);
            let Some(Some(mut t)) = bucket.remove(&url) else {
                continue;
            };
            changed = true;
            if bucket.contains_key(&new_url) {
                dropped += 1;
                continue;
            }
            Arc::make_mut(&mut t).insert("url".into(), json!(new_url));
            bucket.insert(new_url, Some(t));
            migrated += 1;
        }
        changed
    });
    Response::json_line(
        200,
        &json!({"ok": true, "migrated": migrated, "droppedAsDup": dropped}),
    )
}

// ------------------------------------------------------------ testfetch

/// `handleDevTestFetch`: запрос главной трекера обычным клиентом с кукой из
/// конфига. `nocookie=true` — без куки (запроса тогда нет), `ua=` — свой UA.
pub(crate) async fn test_fetch(s: &Server, req: &Request) -> Response {
    let q = req.query();
    let tracker = gostr::to_lower(q.get("tracker").trim());
    if tracker.is_empty() {
        return Response::json_line(400, &json!({"error": "tracker param required"}));
    }
    let cfg = s.config();
    let t = &cfg.trackers;
    let settings = match tracker.as_str() {
        "megapeer" => &t.megapeer,
        "bitru" => &t.bitru,
        "rutor" => &t.rutor,
        "torrentby" => &t.torrent_by,
        _ => {
            return Response::json_line(
                400,
                &json!({"error": format!("unknown tracker: {tracker}")}),
            );
        }
    };
    let (host, alias) = (settings.host.clone(), settings.alias.clone());
    let mut cookie = settings.cookie.clone();
    let test_url = if alias.is_empty() {
        format!("{}/", host.trim_end_matches('/'))
    } else {
        format!("{}/", alias.trim_end_matches('/'))
    };
    let mut has_cookie = !cookie.is_empty();
    // Go показывает первые 30 знаков куки; здесь — только имена.
    let preview = if has_cookie {
        cookie
            .split(';')
            .filter_map(|p| p.split_once('=').map(|(n, _)| n.trim()))
            .filter(|n| !n.is_empty())
            .map(|n| format!("{n}=…"))
            .collect::<Vec<_>>()
            .join("; ")
    } else {
        String::new()
    };
    let ua_param = q.get("ua");
    let ua = if ua_param.is_empty() {
        TESTFETCH_UA.to_owned()
    } else {
        ua_param
    };
    if q.get("nocookie") == "true" {
        cookie.clear();
        has_cookie = false;
    }
    let mut pairs = vec![
        ("tracker", val(json!(tracker))),
        ("host", val(json!(host))),
        ("alias", val(json!(alias))),
        ("testURL", val(json!(test_url))),
        ("hasCookie", has_cookie.to_string()),
        ("cookiePreview", val(json!(preview))),
        ("userAgent", val(json!(ua))),
    ];
    if has_cookie {
        let got =
            ulov_fetch::plain_get(&test_url, &ua, &cookie, Duration::from_secs(15), 5 << 20).await;
        let std_client = match got {
            Ok(r) => {
                let mut snippet = String::from("\"");
                cron_json::write_bytes(&mut snippet, &r.body[..r.body.len().min(300)]);
                snippet.push('"');
                obj(vec![
                    ("status", r.status.to_string()),
                    ("bodyLen", r.body.len().to_string()),
                    ("error", "\"\"".into()),
                    ("snippet", snippet),
                ])
            }
            Err(e) => obj(vec![("error", val(json!(e)))]),
        };
        pairs.push(("stdClient", std_client));
    }
    json_line_raw(200, obj(pairs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_like_go() {
        assert_eq!(recompute_size_bytes("1,5 GB"), 1_610_612_736);
        assert_eq!(recompute_size_bytes(" 700 мб "), 734_003_200);
        assert_eq!(recompute_size_bytes("2 ТБ"), 2_199_023_255_552);
        assert_eq!(recompute_size_bytes("1.5\u{a0}GB"), 1_610_612_736);
        assert_eq!(recompute_size_bytes("100 KB"), 0);
        assert_eq!(recompute_size_bytes("abc GB"), 0);
        assert_eq!(recompute_size_bytes("1_0 GB"), 0);
        assert_eq!(recompute_size_bytes("GB"), 0);
        assert_eq!(recompute_size_bytes("1e400 GB"), i64::MIN);
        assert_eq!(recompute_size_bytes("inf MB"), i64::MIN);
    }

    #[test]
    fn to_int64_any_like_go() {
        assert_eq!(to_int64_any(Some(&json!(1.9))), 1);
        assert_eq!(to_int64_any(Some(&json!(-1.9))), -1);
        assert_eq!(to_int64_any(Some(&json!(1e300))), i64::MIN);
        assert_eq!(to_int64_any(Some(&json!(" 42 "))), 42);
        assert_eq!(to_int64_any(Some(&json!("+42"))), 42);
        assert_eq!(to_int64_any(Some(&json!("4.2"))), 0);
        assert_eq!(to_int64_any(Some(&json!("99999999999999999999"))), i64::MAX);
        assert_eq!(
            to_int64_any(Some(&json!("-99999999999999999999"))),
            i64::MIN
        );
        assert_eq!(to_int64_any(Some(&json!("-9223372036854775808"))), i64::MIN);
        assert_eq!(to_int64_any(Some(&json!(true))), 0);
        assert_eq!(to_int64_any(None), 0);
    }

    #[test]
    fn default_int_like_go() {
        assert_eq!(default_int("", 20), 20);
        assert_eq!(default_int("5", 20), 5);
        assert_eq!(default_int("+5", 20), 5);
        assert_eq!(default_int("-5", 20), -5);
        assert_eq!(default_int("5x", 20), 20);
        assert_eq!(default_int("99999999999999999999", 20), 20);
    }

    #[test]
    fn knaben_suffix_is_kept_once() {
        let source = "Some Movie 2020 1080P | rutracker";
        let suffix = KNABEN_SUFFIX.find(source).map_or("", |m| m.as_str());
        assert_eq!(suffix, " | rutracker");
        let base = &source[..source.len() - suffix.len()];
        let title = knaben::build_title_for_filedb(base.trim_end_matches(' ')) + suffix;
        assert_eq!(title, "Some Movie 2020 1080p | rutracker");
    }
}
