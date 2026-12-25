use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use crate::value::Torrent;

const KEY: &str = "имя:name";

fn row(title: &str, sid: i64) -> Option<Arc<Torrent>> {
    let v = json!({"title": title, "name": "Имя", "originalname": "Name", "sid": sid, "sizeName": "1 GB"});
    let Value::Object(t) = v else { unreachable!() };
    Some(t.into())
}

fn db(dir: &tempfile::TempDir) -> Db {
    let mut cfg = ulov_config::Config::defaults();
    cfg.evercache.enable = false;
    Db::new(cfg, dir.path())
}

fn sids(db: &Db) -> Vec<(String, i64)> {
    let b = db.open_read(KEY).unwrap();
    b.iter()
        .map(|(u, t)| (u.clone(), t.as_ref().unwrap()["sid"].as_i64().unwrap()))
        .collect()
}

fn pairs(v: &[(&str, i64)]) -> Vec<(String, i64)> {
    v.iter().map(|(u, s)| ((*u).to_string(), *s)).collect()
}

/// Два парсера взяли один бакет, и второй сохранил позже: у Go правки первого
/// пропали бы все.
#[test]
fn a_late_save_keeps_the_changes_of_others() {
    for flushed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = db(&dir);
        let start = ["a", "b", "c", "d", "e"].map(|u| (u.to_string(), row(u, 1)));
        db.save_bucket(KEY, Bucket::from(start), GoTime::now());

        let mut slow = db.open_draft(KEY).unwrap();
        let mut fast = db.open_draft(KEY).unwrap();
        fast.insert("a".into(), row("a", 10));
        fast.insert("new-fast".into(), row("x", 11));
        fast.insert("both".into(), row("x", 12));
        fast.remove("b");
        fast.insert("e".into(), row("e", 13));
        db.save_draft(KEY, fast, GoTime::now());
        if flushed {
            db.save_changes_to_file_now().unwrap();
        }

        slow.insert("c".into(), row("c", 20));
        slow.insert("new-slow".into(), row("y", 21));
        slow.insert("both".into(), row("y", 22));
        slow.remove("d");
        slow.remove("e");
        db.save_draft(KEY, slow, GoTime::now());
        assert_eq!(
            sids(&db),
            pairs(&[
                ("a", 10),
                ("both", 22),
                ("c", 20),
                ("new-fast", 11),
                ("new-slow", 21)
            ])
        );
    }
}

/// Бакет никто не трогал — то же, что `save_bucket`: вычисляемые поля считаются у
/// всех записей.
#[test]
fn an_undisturbed_draft_is_a_plain_save() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);
    let path = db.path_db(KEY);
    let raw = Bucket::from([
        ("a".to_string(), row("a 1080p", 1)),
        ("null".to_string(), None),
    ]);
    crate::bucket::write_bucket_file(&path, &raw).unwrap();
    let mut draft = db.open_draft(KEY).unwrap();
    draft.insert("b".into(), row("b 720p", 2));
    db.save_draft(KEY, draft, GoTime::now());
    let mut want = raw;
    want.insert("b".into(), row("b 720p", 2));
    db.prepare_bucket_details(&mut want);
    let got = db.open_read(KEY).unwrap();
    assert_eq!(got, want);
    assert_eq!(got["a"].as_ref().unwrap()["quality"], 1080);
}

/// Бакет, которого больше нет, не воскресает, а испорченный не считается пустым.
#[test]
fn a_removed_and_a_broken_bucket() {
    let both = pairs(&[("a", 1), ("b", 2)]);
    for (case, want) in [
        ("emptied", pairs(&[("b", 2)])),
        ("removed", pairs(&[("b", 2)])),
        ("broken", both.clone()),
        // Базу никто не трогал: файл второй раз не читается.
        ("untouched", both),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = db(&dir);
        let start = Bucket::from([("a".to_string(), row("a", 1))]);
        db.save_bucket(KEY, start, GoTime::now());
        db.save_changes_to_file_now().unwrap();
        let mut draft = db.open_draft(KEY).unwrap();
        draft.insert("b".into(), row("b", 2));
        let path = db.path_db(KEY);
        match case {
            "emptied" => db.save_bucket(KEY, Bucket::new(), GoTime::now()),
            "broken" => std::fs::write(&path, "not gzip").unwrap(),
            _ => std::fs::remove_file(&path).unwrap(),
        }
        if matches!(case, "removed" | "broken") {
            db.bucket_changed(KEY, &path);
        }
        db.save_draft(KEY, draft, GoTime::now());
        assert_eq!(sids(&db), want, "{case}");
    }
}

/// Любая правка бакета мимо черновика заметна при его сохранении.
#[test]
fn every_change_is_noticed() {
    type Change = fn(&Db);
    let changes: [(&str, Change); 5] = [
        ("save", |db| {
            let b = Bucket::from([("x".to_string(), row("x", 9))]);
            db.save_bucket(KEY, b, GoTime::now());
        }),
        ("attempt", |db| {
            assert!(
                db.set_ffprobe_attempt(KEY, "a", &"a".repeat(40), 3)
                    .unwrap()
            );
        }),
        ("restore", |db| {
            db.flush_dirty_buckets();
            let live = db.path_db(KEY);
            let rel = live.strip_prefix(db.data_dir().join("fdb")).unwrap();
            let copy = db.data_dir().join("backup/fdb-01-12-2026").join(rel);
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            let old = Bucket::from([("old".to_string(), row("old", 4))]);
            crate::bucket::write_bucket_file(&copy, &old).unwrap();
            db.restore_bucket_from_snapshot(KEY, "").unwrap();
            assert!(db.open_read(KEY).unwrap().contains_key("old"));
        }),
        ("nulls", |db| {
            assert_eq!(db.remove_null_values().unwrap(), (1, 1))
        }),
        ("nulls on disk", |db| {
            db.flush_dirty_buckets();
            assert_eq!(db.remove_null_values().unwrap(), (1, 1));
        }),
    ];
    for (name, change) in changes {
        let dir = tempfile::tempdir().unwrap();
        let db = db(&dir);
        let mut a = row("a", 1);
        let magnet = format!("magnet:?xt=urn:btih:{}", "a".repeat(40));
        Arc::make_mut(a.as_mut().unwrap()).insert("magnet".into(), magnet.into());
        let start = [("a".to_string(), a), ("null".to_string(), None)];
        db.save_bucket(KEY, Bucket::from(start), GoTime::now());
        let mut draft = db.open_draft(KEY).unwrap();
        draft.insert("b".into(), row("b", 2));
        change(&db);
        let mut want = db.open_read(KEY).unwrap();
        db.save_draft(KEY, draft, GoTime::now());
        let got = db.open_read(KEY).unwrap();
        want.insert("b".into(), got["b"].clone());
        assert_eq!(got, want, "{name}");
    }
}

/// Записи, которых парсер не трогал, у всех копий бакета одни и те же, а его
/// правки чужим копиям не видны.
#[test]
fn untouched_records_are_shared() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(&dir);
    let start = ["a", "b"].map(|u| {
        let mut t = row(u, 1);
        // Как у записей из `merge_torrent`: без `_sn` поля считаются при каждом сохранении.
        Arc::make_mut(t.as_mut().unwrap()).insert("_sn".into(), "имя".into());
        (u.to_string(), t)
    });
    db.save_bucket(KEY, Bucket::from(start), GoTime::now());
    let before = db.open_read(KEY).unwrap();
    let mut draft = db.open_draft(KEY).unwrap();
    let incoming = row("b", 5).unwrap();
    let merged = crate::merge_torrent(draft["b"].clone(), &incoming, 0);
    draft.insert("b".into(), merged.torrent);
    db.save_draft(KEY, draft, GoTime::now());
    let after = db.open_read(KEY).unwrap();
    let same = |u: &str| Arc::ptr_eq(before[u].as_ref().unwrap(), after[u].as_ref().unwrap());
    assert!(same("a") && !same("b"));
    assert_eq!(before["b"].as_ref().unwrap()["sid"], 1);
    assert_eq!(after["b"].as_ref().unwrap()["sid"], 5);
}
