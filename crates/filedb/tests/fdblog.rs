//! Журнал изменений базы (`logFdb`) против эталона Go (`golden/fdblog.json`,
//! генератор — `tools/fdb-golden`, режим `fdblog`).
//!
//! Шаги повторяются на настоящей [`Db`] с `logFdb: true`, и строки журнала
//! после каждого шага сравниваются побайтово (время записи и «сейчас» в
//! полях — `NOW`, строки — по порядку).
//!
//! Осознанное отличие: Go пишет и записи, в которых ничего не поменялось, —
//! размер с диска у него float64, а пересчитанный — int64, и `%v` у них
//! разный. Такие строки (`existing` совпадает с `incoming`) из ожидания
//! убираются; их ровно три, и у всех размер от мегабайта.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::Value;
use ulov_config::Config;
use ulov_filedb::{Bucket, Db, FdbLog, GoTime, Torrent, merge_torrent};

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/fdblog.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn today() -> String {
    ulov_filedb::gotime::local_date_iso_today()
}

fn parse_time(s: &str) -> Option<SystemTime> {
    let ts: jiff::Timestamp = s.parse().ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(ts.as_second()).ok()?))
}

/// То же, что `maskTimes` генератора.
fn mask_times(line: &str, from: SystemTime, to: SystemTime) -> String {
    let mut line = line.to_owned();
    for key in ["ts", "createTime", "updateTime", "checkTime"] {
        let marker = format!("\"{key}\":\"");
        let mut out = String::new();
        let mut rest = line.as_str();
        while let Some(i) = rest.find(&marker) {
            out.push_str(&rest[..i + marker.len()]);
            rest = &rest[i + marker.len()..];
            let j = rest.find('"').unwrap();
            let val = &rest[..j];
            if key == "ts" {
                // `time.RFC3339` в UTC: без дробной части и с `Z`.
                assert!(val.len() == 20 && val.ends_with('Z'), "ts: {val}");
            }
            if parse_time(val).is_some_and(|t| t >= from && t <= to) {
                out.push_str("NOW");
            } else {
                assert_ne!(key, "ts", "ts вне прогона: {val}");
                out.push_str(val);
            }
            rest = &rest[j..];
        }
        out.push_str(rest);
        line = out;
    }
    line
}

/// Строка Go, в которой ничего не поменялось: `existing` и `incoming` равны.
fn unchanged(line: &str) -> bool {
    let v: Value = serde_json::from_str(line).unwrap();
    v.get("existing").is_some() && v.get("existing") == v.get("incoming")
}

#[test]
fn bucket_changes_match_go() {
    let g = golden();
    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("Data");
    let cfg = Config {
        log_fdb: true,
        log_fdb_retention_days: 0,
        ..Config::default()
    };
    let db = Db::new(cfg, &data);
    let log = data.join("log").join(format!("fdb.{}.log", today()));
    let from = SystemTime::now() - Duration::from_secs(60);
    let at = GoTime::from_unix(
        "2021-03-04T05:06:07Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second(),
        0,
    );
    let mut seen = 0;
    let mut dropped = Vec::new();
    for (n, step) in g["steps"].as_array().unwrap().iter().enumerate() {
        let key = step["key"].as_str().unwrap_or_default();
        let input = || serde_json::to_string(&step["input"]).unwrap();
        match step["op"].as_str().unwrap() {
            "save" => {
                let b: Bucket = serde_json::from_str(&input()).unwrap();
                db.save_bucket(key, b, at);
            }
            "merge" => {
                let recs: Vec<Torrent> = serde_json::from_str(&input()).unwrap();
                let mut bucket = db.open_read_or_empty(key).unwrap();
                let mut changed = false;
                for inc in recs {
                    let url = inc["url"].as_str().unwrap().to_owned();
                    let ex = bucket.get(&url).cloned().flatten();
                    let res = merge_torrent(ex, &inc, 0);
                    if !res.changed {
                        continue;
                    }
                    bucket.insert(url, res.torrent);
                    changed = true;
                }
                if changed {
                    db.save_bucket(key, bucket, at);
                }
            }
            "flush" => {
                db.flush_dirty_buckets();
            }
            "corrupt" => {
                let p = db.path_db(key);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, "not gzip").unwrap();
            }
            op => panic!("шаг {op}"),
        }
        db.flush_fdb_log();
        let text = fs::read_to_string(&log).unwrap_or_default();
        assert!(text.is_empty() || text.ends_with('\n'));
        let all: Vec<&str> = text.lines().collect();
        let to = SystemTime::now() + Duration::from_secs(60);
        let mut got: Vec<String> = all[seen..]
            .iter()
            .map(|l| mask_times(l, from, to))
            .collect();
        seen = all.len();
        got.sort();
        let mut want = Vec::new();
        for l in step["lines"].as_array().unwrap() {
            let l = l.as_str().unwrap().to_owned();
            if unchanged(&l) {
                dropped.push(l);
            } else {
                want.push(l);
            }
        }
        assert_eq!(got, want, "шаг {n}: {} {key}", step["op"]);
    }
    db.close_fdb_log();

    // Строки Go без изменений: после записи на диск — раздачи от мегабайта.
    assert_eq!(dropped.len(), 3, "{dropped:#?}");
    for l in &dropped {
        let v: Value = serde_json::from_str(l).unwrap();
        assert!(v["existing"]["size"].as_f64().unwrap() >= 1e6, "{l}");
    }
}

#[test]
fn cleanup_matches_go() {
    let t = tempfile::tempdir().unwrap();
    let today_name = format!("fdb.{}.log", today());
    let now = SystemTime::now();
    for case in golden()["cleanup"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = t.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        for f in case["files"].as_array().unwrap() {
            let p = dir.join(f["name"].as_str().unwrap());
            if f["symlink"] == true {
                let target = t.path().join(format!("{name}.target"));
                fs::write(&target, vec![0u8; 3 << 20]).unwrap();
                std::os::unix::fs::symlink(&target, &p).unwrap();
                continue;
            }
            if f["dir"] == true {
                fs::create_dir(&p).unwrap();
            } else {
                fs::write(&p, vec![0u8; f["size"].as_u64().unwrap_or(0) as usize]).unwrap();
            }
            let age = f["ageDays"].as_f64().unwrap_or(0.0);
            let mt = now - Duration::from_secs_f64(age * 86_400.0);
            fs::File::open(&p).unwrap().set_modified(mt).unwrap();
        }
        let num = |k: &str| case[k].as_i64().unwrap();
        let l = FdbLog::new(
            &dir,
            num("retentionDays"),
            num("maxSizeMb"),
            num("maxFiles"),
        );
        let entry = |url: &str| -> Bucket {
            serde_json::from_value(serde_json::json!({ url: {"t": "v"} })).unwrap()
        };
        if case["current"] == true {
            l.log_bucket_changes("k", &Bucket::new(), &entry("u1"));
            l.flush();
        }
        l.cleanup();
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| {
                let n = e.unwrap().file_name().into_string().unwrap();
                if n == today_name { "TODAY".into() } else { n }
            })
            .collect();
        left.sort();
        let want: Vec<String> = serde_json::from_value(case["remaining"].clone()).unwrap();
        assert_eq!(left, want, "{name}");
        l.log_bucket_changes("k", &Bucket::new(), &entry("u2"));
        l.close();
        let lines = fs::read_to_string(dir.join(&today_name))
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(lines as i64, num("todayLines"), "{name}");
    }
}

/// Очистка — после записи индекса; без `logFdb` журнала нет совсем.
#[test]
fn the_index_save_cleans_up_and_the_log_is_off_by_default() {
    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("Data");
    fs::create_dir_all(data.join("log")).unwrap();
    let old = data.join("log/fdb.2000-01-01.log");
    fs::write(&old, "x\n").unwrap();
    let cfg = Config {
        log_fdb: true,
        log_fdb_max_files: 1,
        ..Config::default()
    };
    let db = Db::new(cfg, &data);
    let b: Bucket = serde_json::from_str(r#"{"u": {"title": "T"}}"#).unwrap();
    db.save_bucket("a:b", b.clone(), GoTime::now());
    db.flush_fdb_log();
    assert!(old.exists());
    db.save_changes_to_file_now().unwrap();
    assert!(!old.exists());
    let log = data.join(format!("log/fdb.{}.log", today()));
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    db.save_bucket("c:d", b.clone(), GoTime::now());
    db.close_fdb_log();
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);

    let off = t.path().join("Off");
    let db = Db::new(Config::default(), &off);
    db.save_bucket("a:b", b, GoTime::now());
    db.save_changes_to_file_now().unwrap();
    db.close_fdb_log();
    assert!(!off.join("log").exists());
}
