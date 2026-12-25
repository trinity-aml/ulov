//! Запись дорожек (`TracksDb::put`) и числа попыток их анализа
//! (`Db::set_ffprobe_attempt`). Сверка с Go — в `ulov-tracks`
//! (`tests/manager.rs`), здесь — то, чего у Go нет: замок ключа, несохранённая
//! версия бакета, запись через временный файл.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use ulov_filedb::tracks::{FfStream, TracksDb};
use ulov_filedb::{Bucket, Db, as_int, name_to_hash};

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn streams(codec: &str) -> Vec<FfStream> {
    vec![FfStream {
        codec_name: codec.into(),
        ..Default::default()
    }]
}

fn files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap().flatten() {
        if e.path().is_dir() {
            out.extend(files(&e.path()));
        } else {
            out.push(e.file_name().into_string().unwrap());
        }
    }
    out.sort();
    out
}

#[test]
fn tracks_are_written_through_a_temporary_file() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(TracksDb::new(tmp.path()));
    let dir = tmp.path().join("tracks");
    assert_eq!(
        db.put(HASH, &[]).unwrap_err().to_string(),
        "empty ffprobe streams"
    );
    assert!(!dir.exists());

    db.put(HASH, &streams("ac3")).unwrap();
    // Запись той же раздачи из нескольких потоков: временное имя у них общее.
    let writers: Vec<_> = (0..4)
        .map(|n| {
            let db = db.clone();
            std::thread::spawn(move || {
                for _ in 0..25 {
                    db.put(HASH, &streams(&format!("codec{n}"))).unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    assert_eq!(files(&dir), [&HASH[3..]]);
    let found = db.get_by_info_hash(HASH).unwrap();
    assert!(found[0].codec_name.starts_with("codec"), "{found:?}");

    // Недописанный файл прошлого запуска — не дорожки.
    let next = dir.join("01").join("2");
    fs::write(next.join("f.json.tmp"), [b' '; 64]).unwrap();
    fs::write(next.join(format!("{}.tmp", &HASH[3..])), [b' '; 64]).unwrap();
    let fresh = TracksDb::new(tmp.path());
    assert_eq!(fresh.load().unwrap(), 1);
    assert_eq!(fresh.get_by_info_hash(HASH), Some(found));
}

/// Запись не удалась — прежний файл и набор целы, временного файла нет.
#[test]
fn a_failed_write_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let db = TracksDb::new(tmp.path());
    // На месте файла — каталог.
    let path = tmp.path().join("tracks/01/2").join(&HASH[3..]);
    fs::create_dir_all(&path).unwrap();
    db.put(HASH, &streams("ac3")).unwrap_err();
    assert_eq!(db.count(), 0);
    assert_eq!(files(&tmp.path().join("tracks")), [""; 0]);
}

fn torrent(n: u8) -> serde_json::Map<String, serde_json::Value> {
    let v = json!({
        "title": format!("t{n}"), "name": "Имя", "url": format!("http://{n}"), "sid": 1,
        "magnet": format!("magnet:?xt=urn:btih:{}", HASH.to_uppercase()),
        "updateTime": "2026-01-02T03:04:05Z",
    });
    v.as_object().unwrap().clone()
}

fn saved(dir: &Path, key: &str) -> Db {
    fs::create_dir_all(dir.join("fdb")).unwrap();
    let db = Db::new(ulov_config::Config::defaults(), dir);
    assert!(db.config().evercache.enable, "проверяется и кэш бакетов");
    let bucket = (1..=2).map(|n| (format!("http://{n}"), Some(torrent(n).into())));
    let at = ulov_filedb::gotime::parse_rfc3339_strict("2026-01-02T03:04:05Z").unwrap();
    db.save_bucket(key, bucket.collect(), at);
    db.save_changes_to_file_now().unwrap();
    db
}

fn attempt(b: &Bucket, url: &str) -> i64 {
    as_int(b[url].as_ref().unwrap().get("ffprobe_tryingdata"))
}

#[test]
fn an_attempt_changes_one_number() {
    let tmp = tempfile::tempdir().unwrap();
    let key = name_to_hash("Имя", "Имя");
    let db = saved(tmp.path(), &key);
    let index = (
        db.master_entries(),
        fs::read(tmp.path().join("masterDb.bz")).unwrap(),
    );
    let mut want = db.open_read(&key).unwrap(); // и в кэш

    assert!(db.set_ffprobe_attempt(&key, "http://1", HASH, 3).unwrap());
    let t = want.get_mut("http://1").unwrap().as_mut().unwrap();
    Arc::make_mut(t).insert("ffprobe_tryingdata".into(), 3.into());
    // Из памяти, с диска после записи и в новом процессе.
    assert_eq!(db.open_read(&key).unwrap(), want);
    db.persist_pending_changes();
    assert_eq!(db.open_read(&key).unwrap(), want);
    let fresh = Db::new(ulov_config::Config::defaults(), tmp.path());
    assert_eq!(fresh.open_read(&key).unwrap(), want);

    // Менять нечего: число то же, другая раздача, записи нет.
    for (key, url, hash, n) in [
        (&key, "http://1", HASH, 3),
        (
            &key,
            "http://1",
            "f123456789abcdef0123456789abcdef01234567",
            4,
        ),
        (&key, "http://3", HASH, 4),
    ] {
        assert!(
            !db.set_ffprobe_attempt(key, url, hash, n).unwrap(),
            "{key} {url}"
        );
    }
    assert_eq!(db.dirty_count(), 0);

    // Индекс прежний и в памяти, и на диске.
    db.persist_pending_changes();
    let after = (
        db.master_entries(),
        fs::read(tmp.path().join("masterDb.bz")).unwrap(),
    );
    assert_eq!(after, index);

    // Бакета нет или он не читается — ошибка, и он остаётся как есть.
    let missing = name_to_hash("нет", "нет");
    db.set_ffprobe_attempt(&missing, "http://1", HASH, 4)
        .unwrap_err();
    assert!(!db.path_db(&missing).exists());
    fs::write(db.path_db(&key), b"broken").unwrap();
    let fresh = Db::new(ulov_config::Config::defaults(), tmp.path());
    fresh
        .set_ffprobe_attempt(&key, "http://1", HASH, 4)
        .unwrap_err();
    assert_eq!(fresh.dirty_count(), 0);
}

/// Попытки пишутся под замком ключа: одновременные правки соседних записей
/// бакета и его запись на диск друг друга не затирают.
#[test]
fn attempts_do_not_lose_concurrent_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let key = name_to_hash("Имя", "Имя");
    let db = Arc::new(saved(tmp.path(), &key));
    let writers: Vec<_> = (1..=2)
        .map(|n| {
            let (db, key) = (db.clone(), key.clone());
            std::thread::spawn(move || {
                let url = format!("http://{n}");
                for i in 1..=300 {
                    assert!(db.set_ffprobe_attempt(&key, &url, HASH, i).unwrap());
                    assert_eq!(attempt(&db.open_read(&key).unwrap(), &url), i, "{url}");
                }
            })
        })
        .collect();
    while writers.iter().any(|w| !w.is_finished()) {
        db.flush_dirty_buckets();
    }
    for w in writers {
        w.join().unwrap();
    }
    db.save_changes_to_file_now().unwrap();
    let fresh = Db::new(ulov_config::Config::defaults(), tmp.path());
    let b = fresh.open_read(&key).unwrap();
    assert_eq!(
        (attempt(&b, "http://1"), attempt(&b, "http://2")),
        (300, 300)
    );
}
