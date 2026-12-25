//! Сверка с эталонами, которые построил настоящий код jacred-go
//! (tools/fdb-golden): функции ключей и времени, чтение каталога Data при
//! разных вариантах masterDb.bz и побайтовая запись.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use ulov_filedb::{Bucket, Db, Torrent, TorrentInfo, gotime};

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn load(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(golden().join(name)).unwrap()).unwrap()
}

fn rows<'a>(v: &'a Value, field: &str) -> impl Iterator<Item = &'a Vec<Value>> {
    v[field]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_array().unwrap())
}

#[test]
fn functions_match_go() {
    let f = load("functions.json");
    for r in rows(&f, "searchName") {
        assert_eq!(
            ulov_filedb::search_name(r[0].as_str().unwrap()),
            r[1],
            "SearchName({})",
            r[0]
        );
    }
    for r in rows(&f, "nameToHash") {
        let got = ulov_filedb::name_to_hash(r[0].as_str().unwrap(), r[1].as_str().unwrap());
        assert_eq!(got, r[2], "NameToHash({}, {})", r[0], r[1]);
    }
    for r in rows(&f, "pathDb") {
        let path = ulov_filedb::bucket_path(
            Path::new("D"),
            r[0].as_i64().unwrap(),
            r[1].as_str().unwrap(),
        );
        assert_eq!(
            path.to_str().unwrap(),
            r[2],
            "PathDb levels={} key={}",
            r[0],
            r[1]
        );
    }
    for r in rows(&f, "torrentTime") {
        let mut t = Torrent::new();
        t.insert("updateTime".into(), r[0].clone());
        let ts = ulov_filedb::torrent_time(&t, "updateTime");
        assert_eq!(
            gotime::format_rfc3339_nano(ts),
            r[1],
            "torrentTime({})",
            r[0]
        );
        assert_eq!(
            gotime::to_file_time_utc(ts),
            r[2],
            "ToFileTimeUTC({})",
            r[0]
        );
    }
    for r in rows(&f, "masterTime") {
        let input = r[0].as_str().unwrap();
        let parsed: Result<TorrentInfo, _> =
            serde_json::from_str(&format!(r#"{{"updateTime":{input}}}"#));
        assert_eq!(parsed.is_ok(), r[1], "time.Time.UnmarshalJSON({input})");
        if let Ok(info) = parsed {
            assert_eq!(
                gotime::format_rfc3339_nano(info.update_time),
                r[2],
                "UnmarshalJSON({input})"
            );
        }
    }
    for r in rows(&f, "syncFileTime") {
        assert_eq!(
            gotime::sync_file_time(r[0].as_i64().unwrap()),
            r[1],
            "SyncFileTime({})",
            r[0]
        );
    }
    for r in rows(&f, "normalizeFileTime") {
        assert_eq!(
            gotime::normalize_file_time(r[0].as_i64().unwrap()),
            r[1],
            "NormalizeFileTime({})",
            r[0]
        );
    }
    for r in rows(&f, "values") {
        let v = Some(&r[0]);
        assert_eq!(
            ulov_filedb::as_string(v).as_ref(),
            r[1],
            "asString({})",
            r[0]
        );
        assert_eq!(ulov_filedb::as_int(v), r[2], "asInt({})", r[0]);
        assert_eq!(
            json!(ulov_filedb::as_string_slice(v)),
            r[3],
            "asStringSlice({})",
            r[0]
        );
    }
}

/// Go держит числа как float64, Rust — точно; сравниваем по значению float64.
/// Верхний `null` вместо бакета Go отдаёт как nil-карту, Rust — как пустой бакет.
fn normalize(v: &mut Value) {
    match v {
        Value::Number(n) => *v = json!(n.as_f64().unwrap()),
        Value::Array(a) => a.iter_mut().for_each(normalize),
        Value::Object(m) => {
            if let Some(b @ Value::Null) = m.get_mut("bucket") {
                *b = json!({});
            }
            m.values_mut().for_each(normalize);
        }
        _ => {}
    }
}

/// Осознанные отличия от Go: (вариант masterDb, ключ, что у Go, что у Rust).
const DEVIATIONS: &[(&str, &str, &str, &str)] = &[
    // Испорченный поток deflate: Go не считает это порчей и не убирает бакет в карантин.
    ("crafted", "badflate:badflate", "other", "corrupt"),
    ("plain", "badflate:badflate", "other", "corrupt"),
];

#[test]
fn reads_data_dir_like_go() {
    for variant in ["gosaved", "crafted", "plain", "badtime", "empty", "absent"] {
        let tmp = tempfile::tempdir().unwrap();
        support::copy_dir(&golden().join("fdb"), &tmp.path().join("fdb")).unwrap();
        let master = golden().join("masters").join(format!("{variant}.bz"));
        if master.exists() {
            std::fs::copy(&master, tmp.path().join("masterDb.bz")).unwrap();
        }
        let mut want = load(&format!("{variant}.dump.json"));
        for (v, key, go, rust) in DEVIATIONS {
            if *v == variant {
                assert_eq!(
                    want["buckets"][key]["error"], *go,
                    "{variant}: эталон Go изменился для {key}"
                );
                want["buckets"][key]["error"] = json!(rust);
            }
        }
        let mut got = support::dump(tmp.path());
        normalize(&mut want);
        normalize(&mut got);
        for field in ["master", "fast", "ordered", "lastUpdate"] {
            assert_eq!(got[field], want[field], "{variant}: {field}");
        }
        let (got_b, want_b) = (
            got["buckets"].as_object().unwrap(),
            want["buckets"].as_object().unwrap(),
        );
        assert_eq!(got_b.len(), want_b.len(), "{variant}: число бакетов");
        for (key, w) in want_b {
            assert_eq!(&got_b[key], w, "{variant}: бакет {key}");
        }
    }
}

/// То, что Rust пишет, совпадает с тем, что пишет Go, байт в байт после
/// распаковки: и бакеты, и индекс.
#[test]
fn writes_the_same_json_as_go() {
    let tmp = tempfile::tempdir().unwrap();
    support::copy_dir(&golden().join("fdb"), &tmp.path().join("fdb")).unwrap();
    std::fs::copy(
        golden().join("masters/gosaved.bz"),
        tmp.path().join("masterDb.bz"),
    )
    .unwrap();
    let db = Db::new(ulov_config::Config::defaults(), tmp.path());
    db.rebuild_indexes().unwrap();

    let entries = db.unordered_master_entries();
    assert_eq!(entries.len(), 4);
    let mut originals = Vec::new();
    for e in &entries {
        let path = db.path_db(&e.key);
        originals.push((path.clone(), support::gunzip(&path)));
        let bucket: Bucket = db.open_read(&e.key).unwrap();
        db.save_bucket(&e.key, bucket, e.value.update_time);
    }
    db.save_changes_to_file_now().unwrap();
    for (path, original) in originals {
        let rewritten = support::gunzip(&path);
        assert_eq!(
            String::from_utf8_lossy(&rewritten),
            String::from_utf8_lossy(&original),
            "{}",
            path.display()
        );
    }
    assert_eq!(
        String::from_utf8_lossy(&support::gunzip(&tmp.path().join("masterDb.bz"))),
        String::from_utf8_lossy(&support::gunzip(&golden().join("masters/gosaved.bz"))),
        "masterDb.bz"
    );
}

// ------------------------------------------------- UpdateFullDetails и MergeTorrent

/// Числа — как float64 (Go читает их из JSON так), списки, порядок которых у Go
/// случаен (`voices`, `languages`, `seasons`), — по возрастанию.
fn normalize_go(v: &Value) -> Value {
    match v {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(a) => Value::Array(a.iter().map(normalize_go).collect()),
        Value::Object(o) => {
            let mut out = serde_json::Map::new();
            for (k, x) in o {
                let mut x = normalize_go(x);
                if matches!(k.as_str(), "voices" | "languages" | "seasons")
                    && let Value::Array(a) = &mut x
                {
                    a.sort_by(|p, q| match (p, q) {
                        (Value::Number(p), Value::Number(q)) => {
                            p.as_f64().unwrap().total_cmp(&q.as_f64().unwrap())
                        }
                        _ => p.as_str().cmp(&q.as_str()),
                    });
                }
                out.insert(k.clone(), x);
            }
            Value::Object(out)
        }
        _ => v.clone(),
    }
}

/// Осознанные отличия озвучек от Go (`voicematch.rs`): название, что нашёл Go,
/// что здесь (озвучки), язык здесь. Языки у Go те же, кроме строки с «Ozz».
const VOICES: [(&str, &[&str], &[&str], &str); 3] = [
    // «Гоблин» — другое имя «Д. Пучков».
    (
        "Матрица (1999) WEB-DL 1080p | D, Гоблин",
        &["Гоблин", "Дубляж"],
        &["Д. Пучков", "Дубляж"],
        "rus",
    ),
    // Имён не длиннее четырёх байтов Go не ищет вовсе; «Laci» и здесь отброшено
    // (`VOICE_DROPPED`).
    (
        "Матрица (1999) 1080p x dub Ozz Laci",
        &["Дубляж"],
        &["Ozz", "Дубляж"],
        "rus",
    ),
    // «QTV» — то же правило длины; у слитного имени одно написание с раздельным.
    (
        "Матрица (1999) | QTV | ТакТребаПродакшн",
        &["ТакТребаПродакшн"],
        &["QTV", "Так Треба Продакшн"],
        "ukr",
    ),
];

#[test]
fn full_details_match_go() {
    let mut d = load("details.json");
    for (title, go, voices, language) in VOICES {
        let mut used = 0;
        for c in d["fullDetails"].as_array_mut().unwrap() {
            let t = &mut c[1];
            if t["title"] == title && normalize_go(t)["voices"] == json!(go) {
                t["voices"] = json!(voices);
                t["languages"] = json!([language]);
                used += 1;
            }
        }
        assert!(used > 0, "лишнее отличие: {title}");
    }
    let cases = d["fullDetails"].as_array().unwrap();
    assert!(cases.len() > 90);
    for c in cases {
        let mut t: Torrent = c[0].as_object().unwrap().clone();
        ulov_filedb::update_full_details(&mut t, None);
        assert_eq!(
            normalize_go(&Value::Object(t)),
            normalize_go(&c[1]),
            "UpdateFullDetails({})",
            c[0]
        );
    }
}

#[test]
fn merge_torrent_matches_go() {
    let d = load("details.json");
    let cases = d["merge"].as_array().unwrap();
    assert!(cases.len() > 40);
    for c in cases {
        let existing = c["existing"].as_object().cloned();
        let before = existing
            .as_ref()
            .and_then(|e| e.get("updateTime"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let r = ulov_filedb::merge_torrent(
            existing.map(Arc::new),
            c["incoming"].as_object().unwrap(),
            c["attempt"].as_i64().unwrap(),
        );
        let mut got = r
            .torrent
            .map_or(Value::Null, |t| Value::Object(Arc::unwrap_or_clone(t)));
        if let Some(u) = got.get("updateTime").and_then(Value::as_str)
            && !u.is_empty()
            && u != before
            && r.time_updated
        {
            got["updateTime"] = json!("<now>");
        }
        let what = format!("MergeTorrent({}, {})", c["existing"], c["incoming"]);
        assert_eq!(normalize_go(&got), normalize_go(&c["torrent"]), "{what}");
        assert_eq!(r.changed, c["changed"], "changed: {what}");
        assert_eq!(r.is_new, c["isNew"], "isNew: {what}");
        assert_eq!(r.needs_full, c["needsFull"], "needsFull: {what}");
        assert_eq!(r.time_updated, c["timeUpdated"], "timeUpdated: {what}");
    }
}

#[test]
fn torrent_ids_match_go() {
    let d = load("details.json");
    for r in rows(&d, "torrentId") {
        let got = ulov_filedb::torrent_id_from_url(r[0].as_str().unwrap(), r[1].as_str().unwrap());
        assert_eq!(json!(got), r[2], "GetTorrentIDFromURL({}, {})", r[0], r[1]);
    }
}
