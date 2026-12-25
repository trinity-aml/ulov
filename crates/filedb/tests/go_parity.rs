//! Порт тестов пакета filedb из jacred-go (corrupt_test, writebucket_test,
//! persistence_loop_test, lastupdatedb_test, searchkeys_test, snapshot_test)
//! и тесты на то, в чём Rust-версия осознанно отличается.

mod support;

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;
use ulov_filedb::{Bucket, Db, GoTime, Torrent, name_to_hash};

fn torrent(v: serde_json::Value) -> Torrent {
    v.as_object().unwrap().clone()
}

fn bucket(url: &str, v: serde_json::Value) -> Bucket {
    Bucket::from([(url.to_owned(), Some(torrent(v).into()))])
}

fn new_db(dir: &Path) -> Db {
    fs::create_dir_all(dir.join("fdb")).unwrap();
    Db::new(ulov_config::Config::defaults(), dir)
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(data).unwrap();
    gz.finish().unwrap()
}

fn write_raw(db: &Db, key: &str, data: &[u8]) -> PathBuf {
    let path = db.path_db(key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    path
}

fn title(b: &Bucket, url: &str) -> String {
    ulov_filedb::as_string(b[url].as_ref().unwrap().get("title")).into_owned()
}

/// Дата `ДД-ММ-ГГГГ` по местному календарю `days` дней назад — так называются снимки.
fn local_date(days_ago: i64) -> String {
    use jiff::ToSpan;
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
    let d = now.checked_sub(days_ago.days()).unwrap().date();
    format!("{:02}-{:02}-{:04}", d.day(), d.month(), d.year())
}

// ---------------------------------------------------------------- corrupt_test.go

#[test]
fn bucket_read_error_names_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = name_to_hash("sport thing", "sport thing");

    let path = write_raw(&db, &key, br#"{"a": "b": "c"}"#);
    let err = db
        .open_read_no_cache(&key)
        .expect_err("битый бакет прочитался без ошибки");
    assert!(
        err.to_string().contains(path.to_str().unwrap()),
        "ошибка не называет файл: {err}"
    );

    write_raw(&db, &key, &gzip(br#"{"a": "b": "c"}"#));
    let err = db
        .open_read_no_cache(&key)
        .expect_err("битый JSON внутри gzip прочитался без ошибки");
    assert!(
        err.to_string().contains(path.to_str().unwrap()),
        "ошибка не называет файл: {err}"
    );
}

#[test]
fn corrupt_json_bucket_is_quarantined() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = name_to_hash("nba 2024 2025", "nba 2024 2025");
    let path = write_raw(&db, &key, &gzip(br#"{"http://x/a": {"title": "A"}: }"#));

    let b = db
        .open_read_or_empty(&key)
        .expect("битый бакет не помещён в карантин");
    assert!(b.is_empty());
    assert!(
        Path::new(&format!("{}.corrupt", path.display())).exists(),
        "нет копии .corrupt"
    );
    assert!(!path.exists(), "битый файл остался на месте");
}

#[test]
fn wrong_type_is_not_treated_as_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = name_to_hash("wrong type", "wrong type");
    let path = write_raw(&db, &key, &gzip(br#"{"http://x/a": "string"}"#));

    let err = db
        .open_read_or_empty(&key)
        .expect_err("значение не того типа прочиталось");
    assert!(
        !err.is_corrupt(),
        "ошибка типа принята за порчу файла: {err}"
    );
    assert!(path.exists(), "читаемый файл убран в карантин");
}

/// Осознанное отличие: испорченный deflate после целого заголовка — порча (в Go — нет).
#[test]
fn damaged_deflate_stream_is_quarantined() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = name_to_hash("bad flate", "bad flate");
    let mut data = gzip(br#"{"http://x/a": {"title": "A"}}"#);
    data[10] = 0x07; // зарезервированный тип блока deflate
    let path = write_raw(&db, &key, &data);

    assert!(db.open_read_or_empty(&key).unwrap().is_empty());
    assert!(!path.exists());
}

// ---------------------------------------------------------------- writebucket_test.go

#[test]
fn save_bucket_concurrent_same_key() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(new_db(tmp.path()));
    let key = name_to_hash("concurrent", "concurrent");
    let handles: Vec<_> = (0..32)
        .map(|i| {
            let (db, key) = (Arc::clone(&db), key.clone());
            std::thread::spawn(move || {
                let url = format!("http://x/{i}");
                db.save_bucket(
                    &key,
                    bucket(&url, json!({"title": "Movie 720p", "trackerName": "rutor"})),
                    GoTime::now(),
                );
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(db.dirty_count(), 1);
    assert_eq!(
        db.open_read(&key).unwrap().len(),
        1,
        "сохраняется бакет целиком, последний победил"
    );
}

// ---------------------------------------------------------------- persistence_loop_test.go

#[test]
fn local_crawler_index_persists_without_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = name_to_hash("local movie", "local movie");
    let row = json!({"name": "local movie", "originalname": "local movie", "url": "https://example.test/1"});
    db.save_bucket(&key, bucket("https://example.test/1", row), GoTime::now());
    db.persist_pending_changes();

    let restored = new_db(tmp.path());
    restored.rebuild_indexes().unwrap();
    assert!(
        restored.master_entries().contains_key(&key),
        "новый ключ потерян"
    );

    let master = tmp.path().join("masterDb.bz");
    let before = fs::metadata(&master).unwrap().modified().unwrap();
    db.persist_pending_changes();
    assert_eq!(
        fs::metadata(&master).unwrap().modified().unwrap(),
        before,
        "чистый индекс переписан"
    );

    db.save_bucket(&key, Bucket::new(), GoTime::now());
    db.save_changes_to_file_now().unwrap();
    let restored = new_db(tmp.path());
    restored.rebuild_indexes().unwrap();
    assert!(
        !restored.master_entries().contains_key(&key),
        "удалённый ключ вернулся"
    );
}

#[test]
fn ordered_cache_reuses_unchanged_index() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = name_to_hash("movie", "movie");
    db.save_bucket(
        &key,
        bucket("https://example.test/1", json!({"name": "movie"})),
        GoTime::now(),
    );
    let first = db.rebuild_ordered_cache();
    let second = db.rebuild_ordered_cache();
    assert!(
        Arc::ptr_eq(&first, &second),
        "неизменный индекс отсортирован заново"
    );
    db.remove_key_from_master_db(&key);
    assert!(
        db.rebuild_ordered_cache().is_empty(),
        "удаление не сбросило кэш"
    );
}

// ---------------------------------------------------------------- lastupdatedb_test.go

#[test]
fn last_update_db_is_utc() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    assert_eq!(db.last_update_db(), "01.01.2000 01:01");
    // 2026-05-09T12:00:00Z
    db.save_bucket(
        "a:a",
        bucket("u", json!({"name": "a"})),
        GoTime::from_unix(1_778_328_000, 0),
    );
    assert_eq!(db.last_update_db(), "09.05.2026 12:00");
}

// ---------------------------------------------------------------- searchkeys_test.go

#[test]
fn matching_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    for key in ["f1:f1themovie", "formula1:f1themovie", "other:other"] {
        db.save_bucket(key, bucket("u", json!({"name": key})), GoTime::now());
    }
    let got = db.matching_shard_keys(&["f1", "f1themovie"], false, 0);
    assert_eq!(
        got,
        HashSet::from(["f1:f1themovie".into(), "formula1:f1themovie".into()])
    );
    assert!(
        db.matching_shard_keys(&[""], true, 0).is_empty(),
        "пустой запрос не должен совпадать со всем"
    );
    assert_eq!(
        db.matching_shard_keys(&["ormula"], true, 0),
        HashSet::from(["formula1:f1themovie".into()])
    );
    assert_eq!(db.matching_shard_keys(&["f1t"], true, 1).len(), 1);
}

/// Отличие от Go: при лимите неточный подбор берёт части по алфавиту, сначала
/// префиксы, потом вхождения. В Go это порядок обхода карты — набор случаен.
#[test]
fn limited_partial_match_is_alphabetical() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    for key in ["zz:az", "ya:xa", "ab:bb", "aa:zz", "ba:ac"] {
        db.save_bucket(key, bucket("u", json!({"name": key})), GoTime::now());
    }
    let got = |limit| {
        let mut v: Vec<String> = db
            .matching_shard_keys(&["a"], true, limit)
            .iter()
            .map(|k| k.to_string())
            .collect();
        v.sort();
        v
    };
    // Префиксы по алфавиту: aa → aa:zz, ab → ab:bb, ac → ba:ac, az → zz:az.
    assert_eq!(got(2), ["aa:zz", "ab:bb"]);
    assert_eq!(got(3), ["aa:zz", "ab:bb", "ba:ac"]);
    // Префиксы кончились — вхождения: ba (уже взят), xa → ya:xa.
    assert_eq!(got(5), ["aa:zz", "ab:bb", "ba:ac", "ya:xa", "zz:az"]);
}

// ---------------------------------------------------------------- snapshot_test.go

fn seed(db: &Db, name: &str, url: &str, title: &str) -> String {
    let key = name_to_hash(name, name);
    let row =
        json!({"title": title, "name": name, "originalname": name, "trackerName": "rutracker"});
    db.save_bucket(&key, bucket(url, row), GoTime::now());
    key
}

#[test]
fn snapshot_survives_a_bucket_rewrite() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = seed(&db, "snapshot probe", "http://x/a", "ПЕРВОЕ");
    db.save_changes_to_file_now().unwrap(); // запись индекса делает и снимок
    let snap = tmp
        .path()
        .join("backup")
        .join(format!("fdb-{}", local_date(0)));
    assert!(snap.is_dir(), "снимок не создан");

    seed(&db, "snapshot probe", "http://x/a", "ВТОРОЕ");
    db.save_changes_to_file_now().unwrap();
    assert_eq!(
        title(&db.open_read_no_cache(&key).unwrap(), "http://x/a"),
        "ВТОРОЕ"
    );

    let rel = db
        .path_db(&key)
        .strip_prefix(tmp.path().join("fdb"))
        .unwrap()
        .to_owned();
    let snap_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(snap_dir.path().join("fdb").join(rel.parent().unwrap())).unwrap();
    fs::copy(snap.join(&rel), snap_dir.path().join("fdb").join(&rel)).unwrap();
    let old = new_db(snap_dir.path()).open_read_no_cache(&key).unwrap();
    assert_eq!(
        title(&old, "http://x/a"),
        "ПЕРВОЕ",
        "снимок изменился вместе с живыми данными"
    );
}

#[test]
fn snapshot_carries_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    seed(&db, "index probe", "http://x/b", "T");
    db.save_changes_to_file_now().unwrap();
    let snap = tmp
        .path()
        .join("backup")
        .join(format!("fdb-{}", local_date(0)));
    assert!(
        snap.join("masterDb.bz").exists(),
        "в снимке нет masterDb.bz"
    );
    assert!(
        tmp.path()
            .join(format!("masterDb_{}.bz", local_date(0)))
            .exists(),
        "нет копии индекса за сегодня"
    );
}

#[test]
fn partial_snapshot_is_never_published() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    seed(&db, "partial probe", "http://x/c", "T");
    let stale = tmp.path().join("backup/fdb-01-01-2020.partial");
    fs::create_dir_all(&stale).unwrap();
    db.save_changes_to_file_now().unwrap();
    assert!(!stale.exists(), "недостроенный снимок не убран");
    for e in fs::read_dir(tmp.path().join("backup")).unwrap() {
        let name = e.unwrap().file_name();
        assert!(
            !name.to_string_lossy().ends_with(".partial"),
            "остался {name:?}"
        );
    }
}

#[test]
fn old_snapshots_and_index_backups_are_pruned() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    seed(&db, "prune probe", "http://x/d", "T");
    let backup = tmp.path().join("backup");
    let old = backup.join(format!("fdb-{}", local_date(4)));
    let keep = backup.join(format!("fdb-{}", local_date(1)));
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(&keep).unwrap();
    let old_master = tmp.path().join(format!("masterDb_{}.bz", local_date(4)));
    let keep_master = tmp.path().join(format!("masterDb_{}.bz", local_date(1)));
    fs::write(&old_master, b"x").unwrap();
    fs::write(&keep_master, b"x").unwrap();

    db.save_changes_to_file_now().unwrap();
    assert!(!old.exists(), "просроченный снимок не удалён");
    assert!(keep.exists(), "свежий снимок удалён");
    assert!(
        !old_master.exists(),
        "просроченная копия индекса не удалена"
    );
    assert!(keep_master.exists(), "свежая копия индекса удалена");
}

// ---------------------------------------------------------------- отличия от Go

/// Пока несохранённые бакеты пишутся на диск, читатель не должен получить
/// старую версию, а кэш — запомнить её. В jacred-go оба случаются в 20 прогонах из 20.
#[test]
fn flush_never_serves_a_stale_bucket() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(new_db(tmp.path()));
    assert!(
        db.config().evercache.enable,
        "кэш должен быть включён — без него вторая половина не проверяется"
    );
    let key = name_to_hash("probe", "probe");
    let row = |t: &str| {
        bucket(
            "http://x/a",
            json!({"title": t, "name": "probe", "url": "http://x/a"}),
        )
    };
    for _ in 0..3 {
        db.save_bucket(&key, row("OLD"), GoTime::now());
        db.flush_dirty_buckets();
        db.open_read(&key).unwrap(); // старая версия в кэше
        db.save_bucket(&key, row("NEW"), GoTime::now());
        for i in 0..400 {
            db.save_bucket(
                &name_to_hash(&format!("filler {i}"), "x"),
                bucket("u", json!({"title": "t"})),
                GoTime::now(),
            );
        }
        let done = Arc::new(AtomicBool::new(false));
        let flusher = {
            let (db, done) = (Arc::clone(&db), Arc::clone(&done));
            std::thread::spawn(move || {
                db.flush_dirty_buckets();
                done.store(true, Ordering::SeqCst);
            })
        };
        let mut reads = 0;
        while !done.load(Ordering::SeqCst) {
            assert_eq!(
                title(&db.open_read(&key).unwrap(), "http://x/a"),
                "NEW",
                "во время записи прочитана старая версия"
            );
            reads += 1;
        }
        flusher.join().unwrap();
        assert!(reads > 0);
        assert_eq!(
            title(&db.open_read(&key).unwrap(), "http://x/a"),
            "NEW",
            "после записи кэш отдаёт старую версию"
        );
        assert_eq!(db.dirty_count(), 0);
    }
}

#[test]
fn saving_an_empty_bucket_drops_the_key() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = seed(&db, "gone", "http://x/g", "T");
    db.flush_dirty_buckets();
    db.save_bucket(&key, Bucket::new(), GoTime::now());
    assert!(!db.master_entries().contains_key(&key));
    assert!(!db.fast_db().contains_key("gone"));
    assert!(
        db.open_read(&key).unwrap().is_empty(),
        "на диске должен остаться пустой бакет"
    );
    assert_eq!(support::gunzip(&db.path_db(&key)), b"{}\n");
}

#[test]
fn locked_read_modify_write() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = seed(&db, "locked", "http://x/1", "one");
    {
        let (mut b, guard) = db.open_read_or_empty_locked(&key).unwrap();
        b.insert(
            "http://x/2".into(),
            Some(torrent(json!({"title": "two", "name": "locked"})).into()),
        );
        db.save_bucket_locked(&guard, &key, b, GoTime::now());
    }
    db.save_changes_to_file_now().unwrap();
    assert_eq!(db.open_read_no_cache(&key).unwrap().len(), 2);
}

#[test]
fn null_records_survive_a_rewrite() {
    let tmp = tempfile::tempdir().unwrap();
    let db = new_db(tmp.path());
    let key = name_to_hash("nulls", "nulls");
    write_raw(
        &db,
        &key,
        &gzip(br#"{"http://x/null":null,"http://x/ok":{"name":"nulls"}}"#),
    );
    let b = db.open_read(&key).unwrap();
    assert_eq!(b["http://x/null"], None);
    db.save_bucket(&key, b, GoTime::now());
    db.flush_dirty_buckets();
    assert_eq!(
        support::gunzip(&db.path_db(&key)),
        br#"{"http://x/null":null,"http://x/ok":{"name":"nulls"}}
"#
    );
}
