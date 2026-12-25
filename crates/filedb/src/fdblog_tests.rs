use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;

fn bucket(v: Value) -> Bucket {
    serde_json::from_value(v).unwrap()
}

fn today_file(dir: &Path) -> PathBuf {
    dir.join(format!("fdb.{}.log", gotime::local_date_iso_today()))
}

fn lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// `TestFdbLoggerBufferAndFlush`: строки ждут в буфере до `flush`; `close`
/// тоже записывает буфер, а следующая строка открывает файл снова.
#[test]
fn buffer_and_flush() {
    let t = tempfile::tempdir().unwrap();
    let l = FdbLog::new(t.path(), 0, 0, 0);
    l.log_bucket_changes(
        "bucketA",
        &Bucket::new(),
        &bucket(json!({"http://x/1": {"title": "one"}})),
    );
    let path = today_file(t.path());
    assert_eq!(
        fs::read(&path).unwrap_or_default().len(),
        0,
        "записано раньше времени"
    );
    l.flush();
    let got = lines(&path);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["bucket"], "bucketA");
    assert_eq!(got[0]["url"], "http://x/1");
    assert_eq!(got[0]["incoming"], json!({"title": "one"}));
    assert!(got[0].get("existing").is_none());

    l.log_bucket_changes(
        "bucketB",
        &bucket(json!({"http://x/2": {"title": "two"}})),
        &Bucket::new(),
    );
    l.close();
    let got = lines(&path);
    assert_eq!(got.len(), 2);
    assert_eq!(got[1]["existing"], json!({"title": "two"}));
    assert!(got[1].get("incoming").is_none());
    l.log_bucket_changes("bucketC", &Bucket::new(), &bucket(json!({"u": null})));
    l.flush();
    let got = lines(&path);
    assert_eq!(got.len(), 3);
    assert_eq!(
        got[2].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["bucket", "ts", "url"]
    );
}

/// `TestFdbLoggerCleanupHandlesCurrentFile`: удалённый открытый файл
/// создаётся заново со следующей строкой.
#[test]
fn cleanup_handles_the_current_file() {
    let t = tempfile::tempdir().unwrap();
    let l = FdbLog::new(t.path(), 0, 0, 1);
    let stale = t.path().join("fdb.2000-01-01.log");
    fs::write(&stale, "old\n").unwrap();
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"u": {"t": "v"}})));
    l.flush();
    l.cleanup();
    assert!(!stale.exists());
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"u2": {"t": "v"}})));
    l.flush();
    assert_eq!(lines(&today_file(t.path())).len(), 2);

    // Открытый файл старше прочих по имени уходит по числу файлов.
    let later = t.path().join("fdb.9999-01-01.log");
    fs::write(&later, "x\n").unwrap();
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"u3": {"t": "v"}})));
    l.cleanup();
    assert!(later.exists());
    assert!(!today_file(t.path()).exists());
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"u4": {"t": "v"}})));
    l.flush();
    let got = lines(&today_file(t.path()));
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["url"], "u4");
}

/// Буфер уходит на диск сам, через `flush_delay` после первой строки; `flush`
/// отменяет отложенную запись, и следующая строка заводит новую.
///
/// Под нагрузкой сон длиннее заказанного, поэтому «ещё не записано» проверяется,
/// только если срок строки не вышел, а записи тест дожидается.
#[test]
fn the_buffer_is_written_after_the_delay() {
    const DELAY: Duration = Duration::from_millis(300);
    let t = tempfile::tempdir().unwrap();
    let mut l = FdbLog::new(t.path(), 0, 0, 0);
    l.flush_delay = DELAY;
    let path = today_file(t.path());
    let log = |url: &str| {
        let at = Instant::now();
        l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({url: {}})));
        at
    };
    let not_yet = |logged: Instant, written: usize, what: &str| {
        let n = lines(&path).len();
        assert!(logged.elapsed() >= DELAY || n == written, "{what}: {n}");
    };
    let wait_for = |written: usize| {
        let start = Instant::now();
        while lines(&path).len() < written {
            assert!(start.elapsed() < Duration::from_secs(20), "не записано");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let a = log("a");
    std::thread::sleep(Duration::from_millis(100));
    not_yet(a, 0, "первая строка — не сразу");
    wait_for(1);
    assert!(a.elapsed() >= DELAY);

    // Отложенная запись строки b отменена `flush`: проснувшись раньше
    // задержки строки c, она её не пишет.
    log("b");
    l.flush();
    assert_eq!(lines(&path).len(), 2);
    std::thread::sleep(Duration::from_millis(150));
    let c = log("c");
    std::thread::sleep(Duration::from_millis(200));
    not_yet(c, 2, "третья строка — не раньше своей задержки");
    wait_for(3);
    assert!(c.elapsed() >= DELAY);
}

static DATE: Mutex<String> = Mutex::new(String::new());

fn fake_today() -> String {
    DATE.lock().unwrap().clone()
}

/// Первая строка после полуночи уходит в новый файл, а буфер прежнего
/// дописывается в прежний.
#[test]
fn a_new_day_opens_a_new_file() {
    let t = tempfile::tempdir().unwrap();
    let mut l = FdbLog::new(t.path(), 0, 0, 0);
    l.today = fake_today;
    *DATE.lock().unwrap() = "2026-01-01".into();
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"a": {}})));
    *DATE.lock().unwrap() = "2026-01-02".into();
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"b": {}})));
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"c": {}})));
    l.close();
    let urls = |d: &str| -> Vec<Value> {
        lines(&t.path().join(format!("fdb.{d}.log")))
            .into_iter()
            .map(|l| l["url"].clone())
            .collect()
    };
    assert_eq!(urls("2026-01-01"), [json!("a")]);
    assert_eq!(urls("2026-01-02"), [json!("b"), json!("c")]);
}

/// Очистка сначала пишет буфер на диск.
#[test]
fn cleanup_flushes_first() {
    let t = tempfile::tempdir().unwrap();
    let l = FdbLog::new(t.path(), 30, 100, 10);
    l.log_bucket_changes("k", &Bucket::new(), &bucket(json!({"a": {}})));
    l.cleanup();
    assert_eq!(lines(&today_file(t.path())).len(), 1);
}

/// `torrentDetailsEqual`: поля сравниваются как `%v`, без типов.
#[test]
fn equality_is_by_go_sprint() {
    let eq = |a: Value, b: Value| {
        let a: Option<Torrent> = serde_json::from_value(a).unwrap();
        let b: Option<Torrent> = serde_json::from_value(b).unwrap();
        torrents_equal(a.as_ref(), b.as_ref())
    };
    assert!(eq(
        json!({"sid": 5, "t": "x"}),
        json!({"t": "x", "sid": "5"})
    ));
    assert!(eq(
        json!({"a": true, "b": [1, "x"]}),
        json!({"a": "true", "b": "[1 x]"})
    ));
    assert!(eq(json!({"a": null}), json!({"a": "<nil>"})));
    assert!(eq(json!({"s": 1073741824}), json!({"s": 1073741824.0})));
    assert!(eq(json!({"s": 1e6}), json!({"s": "1e+06"})));
    assert!(eq(
        json!({"m": {"b": 1, "a": 2}}),
        json!({"m": "map[a:2 b:1]"})
    ));
    assert!(eq(json!(null), json!({})));
    assert!(eq(json!(null), json!(null)));
    assert!(!eq(json!({"a": null}), json!({})));
    assert!(!eq(json!({"a": 1}), json!({"b": 1})));
    assert!(!eq(json!({"a": 1}), json!({"a": 1, "b": 1})));
    assert!(!eq(json!({"s": 1}), json!({"s": 1.5})));
}

/// Негодные пределы — 0 и меньше — ничего не удаляют; огромный возраст тоже.
#[test]
fn limits_below_one_keep_everything() {
    let t = tempfile::tempdir().unwrap();
    for n in ["fdb.1.log", "fdb.2.log"] {
        fs::write(t.path().join(n), vec![b'x'; 2 << 20]).unwrap();
    }
    for (d, s, f) in [(-1, -1, -1), (0, 0, 0), (i64::MAX, 0, 0), (i64::MIN, 0, 0)] {
        FdbLog::new(t.path(), d, s, f).cleanup();
        assert!(t.path().join("fdb.1.log").exists(), "{d} {s} {f}");
    }
    FdbLog::new(t.path(), 0, 3, 0).cleanup();
    assert!(!t.path().join("fdb.1.log").exists());
    assert!(t.path().join("fdb.2.log").exists());
}
