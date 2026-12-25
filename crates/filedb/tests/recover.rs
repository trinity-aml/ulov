//! Бакеты, которые есть на диске, но пропали из индекса: процесс убили раньше,
//! чем записался `masterDb.bz`.

use std::fs;
use std::path::Path;

use serde_json::json;
use ulov_config::Config;
use ulov_filedb::{Bucket, Db, GoTime};

fn bucket(name: &str, original: &str) -> Bucket {
    let url = format!("http://t.test/{name}");
    let t = json!({
        "url": url, "trackerName": "rutor", "title": format!("{name} / {original} (2020)"),
        "name": name, "originalname": original, "types": ["movie"],
        "magnet": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        "createTime": "2020-01-01T00:00:00Z", "updateTime": "2020-01-01T00:00:00Z",
    });
    Bucket::from([(url, Some(t.as_object().unwrap().clone().into()))])
}

fn open(dir: &Path, levels: i64) -> Db {
    fs::create_dir_all(dir.join("fdb")).unwrap();
    let cfg = Config {
        fdb_path_levels: levels,
        ..Default::default()
    };
    let db = Db::new(cfg, dir);
    db.rebuild_indexes().unwrap();
    db
}

#[test]
fn a_killed_process_does_not_lose_buckets() {
    for levels in [2, 1] {
        let tmp = tempfile::tempdir().unwrap();
        let old = GoTime::from_unix(1_600_000_000, 0);
        let db = open(tmp.path(), levels);
        db.save_bucket("старый:old", bucket("Старый", "Old"), old);
        db.save_changes_to_file_now().unwrap();
        // Индекс больше не пишется: бакеты на диске, ключа в нём нет.
        db.save_bucket("новый:new", bucket("Новый", "New"), old);
        db.save_bucket("пустой:empty", Bucket::new(), old);
        db.flush_dirty_buckets();
        let new = db.path_db("новый:new");
        // Раздача лежит и под своим ключом, и в старом файле под чужим.
        let foreign = db.path_db("Старый:Old");
        fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        fs::copy(db.path_db("старый:old"), &foreign).unwrap();
        // Недописанный, испорченный и посторонний файлы.
        fs::copy(&new, new.with_extension("tmp")).unwrap();
        let broken = db.path_db("битый:broken");
        fs::create_dir_all(broken.parent().unwrap()).unwrap();
        fs::write(&broken, b"").unwrap();
        fs::write(tmp.path().join("fdb/README"), b"x").unwrap();
        drop(db);

        let db = open(tmp.path(), levels);
        assert!(!db.has_key("новый:new"));
        let before = GoTime::now();
        assert_eq!(db.recover_lost_buckets().unwrap(), 1);
        // Найденное уходит в индекс на диске.
        db.save_changes_to_file().unwrap();
        let entries = db.master_entries();
        let mut keys: Vec<_> = entries.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["новый:new", "старый:old"]);
        assert!(entries["новый:new"].update_time >= before);
        assert_eq!(entries["старый:old"].update_time, old);
        assert_eq!(db.recover_lost_buckets().unwrap(), 0);
        drop(db);
        let db = open(tmp.path(), levels);
        assert!(db.has_key("новый:new"));
        assert_eq!(db.recover_lost_buckets().unwrap(), 0);
    }
}
