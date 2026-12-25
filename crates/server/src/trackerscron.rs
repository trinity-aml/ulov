//! Список живых трекеров `Data/trackers.txt` — порт `background/trackerscron.go`.
//!
//! Обходит все бакеты, берёт адреса `tr=` из magnet раздач, отсеивает негодные
//! (`badTrackerURL`) и проверяет остальные: HTTP — любой ответ на GET за 7 с,
//! UDP — «соединение» (пакетов оно не шлёт, так что это проверка имени и
//! порта). Годные пишутся по алфавиту через `\n`. Отдаёт их `/trackers.txt`.
//!
//! Как в Go, идёт только при `evercache.enable` и `validHour <= 0` (по конфигу
//! при запуске): через 20 с после старта, затем раз в час.
//!
//! Отличие от Go: каждый адрес проверяется один раз за прогон. Go проверяет его
//! при каждом появлении в magnet — тысячи запросов к одному трекеру, а у
//! мёртвого ещё и по 7 с таймаута на каждый. Список от этого другим бывает
//! только у трекера, который в одном прогоне то отвечает, то нет.

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use tokio::sync::watch;
use ulov_config::UnixMode;
use ulov_filedb::Db;
use ulov_filedb::as_string;
use ulov_filedb::gostr;
use ulov_filedb::gourl::{self, Url};

/// `trRe`.
static TR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"tr=([^&]+)").unwrap());
/// `nestedAnnounceRe`.
static NESTED_ANNOUNCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^/]+/[^/]+/announce").unwrap());

const CHECK_TIMEOUT: Duration = Duration::from_secs(7);
const FIRST_RUN: Duration = Duration::from_secs(20);
const PERIOD: Duration = Duration::from_secs(3600);

/// `RunTrackersCron`: первый прогон через 20 с, затем раз в час до остановки.
pub async fn run_trackers_cron(
    db: Arc<Db>,
    data_dir: std::path::PathBuf,
    enabled: bool,
    mut stop: watch::Receiver<bool>,
) {
    if !enabled {
        return;
    }
    tokio::select! {
        _ = stop.wait_for(|s| *s) => return,
        _ = tokio::time::sleep(FIRST_RUN) => {}
    }
    if let Err(e) = run_once(&db, &data_dir, &stop).await {
        tracing::warn!("trackers: error / {e}");
    }
    // Как `time.Ticker`, заведённый после первого прогона: такт раз в час,
    // пропущенные такты не копятся.
    let start = tokio::time::Instant::now() + PERIOD;
    let mut ticker = tokio::time::interval_at(start, PERIOD);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.wait_for(|s| *s) => return,
            _ = ticker.tick() => {}
        }
        if let Err(e) = run_once(&db, &data_dir, &stop).await {
            tracing::warn!("trackers: error / {e}");
        }
    }
}

/// `RunTrackersCronOnce`: один обход базы. Остановка посреди обхода — без
/// записи файла.
pub async fn run_once(
    db: &Arc<Db>,
    data_dir: &Path,
    stop: &watch::Receiver<bool>,
) -> Result<(), String> {
    let client = wreq::Client::builder()
        .timeout(CHECK_TIMEOUT)
        .redirect(wreq::redirect::Policy::limited(10))
        .build()
        .map_err(|e| e.to_string())?;
    let mut checked: HashMap<String, bool> = HashMap::new();
    let mut trackers = BTreeSet::new();
    for item in db.unordered_master_entries() {
        if *stop.borrow() {
            return Ok(());
        }
        let (db, key) = (db.clone(), item.key);
        let found = tokio::task::spawn_blocking(move || candidates(&db, &key))
            .await
            .ok()
            .flatten();
        if let Some(list) = found {
            for tr in list {
                let ok = match checked.get(&tr) {
                    Some(&ok) => ok,
                    None => {
                        let ok = check_tracker(&client, &tr, stop).await;
                        checked.insert(tr.clone(), ok);
                        ok
                    }
                };
                if ok {
                    trackers.insert(tr);
                }
            }
        }
        // 1 мс на бакет: полный обход растягивается, диск и процессор не заняты.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let list: Vec<String> = trackers.into_iter().collect();
    std::fs::create_dir_all(data_dir)
        .map_err(|e| crate::crontab::go_path_error("mkdir", data_dir, &e))?;
    // `os.WriteFile(…, 0o644)`: не через временный файл.
    let path = data_dir.join("trackers.txt");
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .unix_mode(0o644)
        .open(&path)
        .and_then(|mut f| f.write_all(list.join("\n").as_bytes()))
        .map_err(|e| crate::crontab::go_path_error("open", &path, &e))
}

/// Адреса трекеров из magnet бакета, уже без негодных. Бакет не читается —
/// `None`.
fn candidates(db: &Db, key: &str) -> Option<Vec<String>> {
    let bucket = db.open_read_no_cache(key).ok()?;
    let mut out = Vec::new();
    for t in bucket.values().flatten() {
        let magnet = as_string(t.get("magnet"));
        let magnet = magnet.trim();
        if magnet.is_empty() || !magnet.contains('&') {
            continue;
        }
        for m in TR.captures_iter(magnet) {
            let raw = m[1].split('?').next().unwrap_or("");
            let Some(bytes) = gourl::query_unescape(raw) else {
                continue;
            };
            let tr = gostr::to_lower(&ulov_cron::gojson::go_lossy_utf8(&bytes));
            let tr = tr.trim();
            if !bad_tracker_url(tr) {
                out.push(tr.to_string());
            }
        }
    }
    Some(out)
}

/// `badTrackerURL`.
fn bad_tracker_url(tr: &str) -> bool {
    tr.is_empty()
        || tr.contains('[')
        || !tr.replace("://", "").contains(':')
        || tr.contains(' ')
        || tr.contains("torrentsmd.eu")
        || NESTED_ANNOUNCE.is_match(tr)
}

/// `checkTrackerWith`: отвечает ли трекер. Остановка — «нет».
async fn check_tracker(client: &wreq::Client, tr: &str, stop: &watch::Receiver<bool>) -> bool {
    let mut stop = stop.clone();
    tokio::select! {
        _ = stop.wait_for(|s| *s) => false,
        ok = tokio::time::timeout(CHECK_TIMEOUT, check(client, tr)) => ok.unwrap_or(false),
    }
}

async fn check(client: &wreq::Client, tr: &str) -> bool {
    if tr.starts_with("http") {
        // `http.NewRequest` разбирает адрес `url.Parse`; запрос — с его `String()`.
        let Ok(u) = Url::parse(tr) else {
            return false;
        };
        return client
            .get(u.to_string())
            .header("User-Agent", "Go-http-client/1.1")
            .send()
            .await
            .is_ok();
    }
    if tr.starts_with("udp:") {
        let t = tr.strip_prefix("udp://").unwrap_or(tr);
        let host_port = t.split('/').next().unwrap_or("");
        let mut parts = host_port.split(':');
        let host = parts.next().unwrap_or("");
        let port = parts.next().unwrap_or("6969");
        return udp_dial(host, port).await;
    }
    false
}

/// `parsePort` и проверка `LookupPort`: пусто — 0, знак `+` или `-`, затем
/// цифры (переполнение насыщается), годно 0–65535. Имя службы (`/etc/services`)
/// Go ищет, здесь это «нет».
fn go_port(s: &str) -> Option<u16> {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let mut n: u64 = 0;
    for b in digits.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        n = (n * 10 + u64::from(b - b'0')).min(1 << 32);
    }
    if neg && n > 0 {
        return None;
    }
    u16::try_from(n).ok()
}

/// `net.Dialer.DialContext("udp", host:port)`: имя разрешается, сокет
/// «соединяется» с первым адресом, который это позволяет. Пустой хост — свой
/// узел, как у Go.
async fn udp_dial(host: &str, port: &str) -> bool {
    let Some(port) = go_port(port) else {
        return false;
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let Ok(addrs) = tokio::net::lookup_host((host, port)).await else {
        return false;
    };
    for addr in addrs {
        let bind = if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        if let Ok(sock) = tokio::net::UdpSocket::bind(bind).await
            && sock.connect(addr).await.is_ok()
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_tracker_urls_like_go() {
        for bad in [
            "",
            "udp://[::1]:80",
            "http://example.com/announce",
            "udp://localhost/announce",
            "http://h:1/a b",
            "http://torrentsmd.eu:80/announce",
            "http://h:1/x/announce",
        ] {
            assert!(bad_tracker_url(bad), "{bad}");
        }
        for good in [
            "http://h:1/announce",
            "udp://h:1",
            "udp:h:1",
            "http://h:1/announce?x=a/b",
        ] {
            assert!(!bad_tracker_url(good), "{good}");
        }
    }

    #[test]
    fn ports_like_go() {
        for (s, want) in [
            ("6969", Some(6969)),
            ("", Some(0)),
            ("0", Some(0)),
            ("000081", Some(81)),
            ("+80", Some(80)),
            ("+", Some(0)),
            ("-0", Some(0)),
            ("-5", None),
            ("65535", Some(65535)),
            ("65536", None),
            ("99999999999999999999999", None),
            ("abc", None),
            ("8 0", None),
        ] {
            assert_eq!(go_port(s), want, "{s:?}");
        }
    }

    #[tokio::test]
    async fn udp_dial_like_go() {
        assert!(udp_dial("127.0.0.1", "6969").await);
        assert!(udp_dial("", "6969").await);
        assert!(udp_dial("localhost", "0").await);
        assert!(!udp_dial("127.0.0.1", "abc").await);
    }
}
