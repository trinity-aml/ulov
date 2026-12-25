//! Анализ раздачи: BitTorrent-клиент (`swarm`) качает в память только то, что
//! читает `ffprobe`, а тот получает файл по HTTP с 127.0.0.1. Порт
//! `tracks/native.go` из jacred-go, где то же делает anacrolix/torrent.
//!
//! На диск не пишется ничего, раздачи назад нет, после анализа раздача и её
//! куски из памяти убираются.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode, header};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use ulov_filedb::tracks::FfStream;

use crate::Analyzer;
use crate::swarm::{Config, Swarm};
use crate::trackers::is_local;

/// Пределы анализа — как в Go, кроме памяти: там прочитанное хранится до конца,
/// и `traffic` служит пределом и для неё.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Сколько ждать сведений о раздаче от участников (`infoWait`).
    pub metadata: Duration,
    /// Сколько работает `ffprobe`.
    pub probe: Duration,
    /// Весь анализ, без ожидания очереди.
    pub total: Duration,
    /// Память под куски раздачи: прочитанное давно уступает место.
    pub memory: u64,
    /// Сколько всего скачать.
    pub traffic: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            metadata: Duration::from_secs(2 * 60),
            probe: Duration::from_secs(5 * 60),
            total: Duration::from_secs(10 * 60),
            memory: 32 << 20,
            traffic: 128 << 20,
        }
    }
}

/// Настройки клиента. `Default` — только трекеры из magnet.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub limits: Limits,
    /// Искать участников и в DHT. Каталог — для файла с известными узлами.
    pub dht: Option<PathBuf>,
    /// Участники, известные заранее.
    pub peers: Vec<SocketAddr>,
    /// Годятся участники и трекеры на этой машине и во внутренней сети. Только
    /// для тестов: адреса приходят от чужих людей.
    pub local: bool,
}

/// Анализ — по одному, как у `NativeAnalyzer` в Go: память под куски отведена на
/// одну раздачу. Порты открыты, только пока он идёт.
pub struct TorrentAnalyzer {
    ffprobe: PathBuf,
    gate: Arc<Semaphore>,
    opts: Options,
}

/// Сколько раз запускать `ffprobe`, если он читал испорченные куски.
const RUNS: usize = 3;

const BUDGET_EXCEEDED: &str = "probe download budget exceeded";

impl TorrentAnalyzer {
    pub fn new(ffprobe: PathBuf, opts: Options) -> TorrentAnalyzer {
        TorrentAnalyzer {
            ffprobe,
            gate: Arc::new(Semaphore::new(1)),
            opts,
        }
    }

    async fn run(
        &self,
        infohash: &str,
        magnets: &[String],
        permit: OwnedSemaphorePermit,
    ) -> Result<Vec<FfStream>, String> {
        let config = Config {
            hash: parse_hash(infohash).ok_or("bad infohash")?,
            trackers: trackers(infohash, magnets, self.opts.local),
            peers: self.opts.peers.clone(),
            dht: self.opts.dht.clone(),
            local: self.opts.local,
            memory: self.opts.limits.memory,
            traffic: self.opts.limits.traffic,
        };
        // Брошен вместе с future — клиент кончается, и очередь свободна.
        let swarm = Arc::new(Swarm::start(config, permit)?);
        let result = self.probe(&swarm).await;
        tracing::debug!(
            "tracks: {infohash}: downloaded {} KiB",
            swarm.received() >> 10
        );
        result
    }

    async fn probe(&self, swarm: &Arc<Swarm>) -> Result<Vec<FfStream>, String> {
        let (start, len) = tokio::time::timeout(self.opts.limits.metadata, swarm.video())
            .await
            .map_err(|_| "metadata timeout: context deadline exceeded")??;

        let (listener, addr) = listen().map_err(|e| format!("bridge listen: {e}"))?;
        let bridge = Bridge {
            swarm: swarm.clone(),
            start,
            len,
        };
        let app = axum::Router::new()
            .fallback(serve_file)
            .with_state(Arc::new(bridge));
        let _server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));

        let url = format!("http://{addr}/stream");
        let ffprobe = async {
            for run in 1.. {
                let failures = swarm.failures();
                let result = run_ffprobe(&self.ffprobe, &url).await;
                // `ffprobe` мог прочесть и испорченное: блоки отдаются до проверки.
                if swarm.failures() == failures || run == RUNS {
                    return result;
                }
            }
            unreachable!()
        };
        tokio::select! {
            r = tokio::time::timeout(self.opts.limits.probe, ffprobe) => {
                r.map_err(|_| "ffprobe: signal: killed".to_owned())?
            }
            // У Go чтение в этом случае зависает до предела ffprobe (5 минут).
            () = swarm.exceeded() => Err(BUDGET_EXCEEDED.to_owned()),
        }
    }
}

/// Слушатель моста. Буфер отправки мал: иначе в него ушли бы мегабайты, которых
/// `ffprobe` не прочтёт.
fn listen() -> std::io::Result<(tokio::net::TcpListener, SocketAddr)> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_send_buffer_size(64 << 10)?;
    socket.bind(([127, 0, 0, 1], 0).into())?;
    let listener = socket.listen(64)?;
    let addr = listener.local_addr()?;
    Ok((listener, addr))
}

fn parse_hash(infohash: &str) -> Option<[u8; 20]> {
    let (digits, rest) = infohash.as_bytes().as_chunks::<2>();
    let mut hash = [0; 20];
    if digits.len() != hash.len() || !rest.is_empty() {
        return None;
    }
    for (byte, pair) in hash.iter_mut().zip(digits) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(hash)
}

impl Analyzer for TorrentAnalyzer {
    fn analyze<'a>(
        &'a self,
        infohash: &'a str,
        magnets: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<FfStream>, String>> {
        async move {
            let permit = self
                .gate
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| e.to_string())?;
            tokio::time::timeout(self.opts.limits.total, self.run(infohash, magnets, permit))
                .await
                .map_err(|_| "context deadline exceeded".to_owned())?
        }
        .boxed()
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `ffprobe` с теми же ключами, что в Go.
async fn run_ffprobe(bin: &Path, url: &str) -> Result<Vec<FfStream>, String> {
    let out = tokio::process::Command::new(bin)
        .args(["-v", "error"])
        .args(["-probesize", "33554432", "-analyzeduration", "10000000"])
        .args(["-print_format", "json", "-show_streams", "-i", url])
        // Статическая сборка johnvansickle падает (segfault) на MPEG-TS: iconv
        // пытается загрузить модули glibc этой машины. Без модулей он просто не
        // перекодирует названия телеканалов, а они здесь не нужны.
        .env("GCONV_PATH", "/nonexistent")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("ffprobe: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(match stderr.trim() {
            "" => format!("ffprobe: {}", out.status),
            text => format!("ffprobe: {text}"),
        });
    }
    let streams = ulov_filedb::tracks::parse_model(&out.stdout)
        .map_err(|e| format!("parse ffprobe output: {e}"))?;
    if streams.is_empty() {
        return Err("ffprobe returned no streams".into());
    }
    Ok(streams)
}

/// Адреса трекеров всех записей раздачи, без повторов. `&amp;` в записях,
/// сделанных jacred-go (rutracker), — это `&`.
fn trackers(infohash: &str, magnets: &[String], local: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut personal = 0;
    for magnet in magnets {
        let magnet = magnet.replace("&amp;", "&");
        let Some((_, query)) = magnet.split_once('?') else {
            continue;
        };
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let value = value.trim();
            if key != "tr" || out.iter().any(|s| s == value) {
                continue;
            }
            let Ok(tracker) = url::Url::parse(value) else {
                continue;
            };
            let known = matches!(tracker.scheme(), "http" | "https" | "udp");
            if !known || (!local && is_local(&tracker)) {
                continue;
            }
            if has_personal_key(&tracker) {
                personal += 1;
                continue;
            }
            out.push(value.to_owned());
        }
    }
    if personal > 0 {
        tracing::debug!(
            "tracks: {infohash}: skipped {personal} announce url(s) with a personal key"
        );
    }
    out
}

/// В адресе личный ключ (`/<ключ>/announce`, `?passkey=<ключ>`, `?pk=<ключ>`).
/// Анонс с ним записал бы скачанное на чужую учётную запись: в `.torrent` bitru,
/// например, лежат ключи тех, кто раздачу выложил. Go такие адреса не отличает.
///
/// В запросе ключ бывает и коротким: у korsars `uk` — 12 знаков.
fn has_personal_key(tracker: &url::Url) -> bool {
    let key = |s: &str, min| s.len() >= min && s.bytes().all(|b| b.is_ascii_alphanumeric());
    tracker.path().split('/').any(|s| key(s, 16))
        || tracker
            .query_pairs()
            .any(|(k, v)| key(&v, 10) || key(&k, 10))
}

/// Что отдаёт HTTP-мост: отрезок раздачи.
struct Bridge {
    swarm: Arc<Swarm>,
    start: u64,
    len: u64,
}

/// Файл раздачи по HTTP: целиком или с места (`Range`). Чтение ждёт, пока нужный
/// кусок скачается; ушёл клиент — поток закрыт, и его куски больше не нужны.
async fn serve_file(State(bridge): State<Arc<Bridge>>, request: Request) -> Response<Body> {
    let plain = |code: StatusCode| {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = code;
        r
    };
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return plain(StatusCode::METHOD_NOT_ALLOWED);
    }
    let (code, start, end) = match parse_range(request.headers(), bridge.len) {
        Ok(None) => (StatusCode::OK, 0, bridge.len),
        Ok(Some((start, end))) => (StatusCode::PARTIAL_CONTENT, start, end),
        Err(()) => {
            let mut r = plain(StatusCode::RANGE_NOT_SATISFIABLE);
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{}", bridge.len)) {
                r.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return r;
        }
    };
    // Читатель заводится и у HEAD, но тут же и пропадает: тела у ответа нет.
    let stream = bridge.swarm.read(bridge.start + start, bridge.start + end);
    let body = Body::from_stream(futures_util::stream::unfold(stream, |mut s| async move {
        let bytes = s.next().await?;
        Some((Ok::<_, std::convert::Infallible>(bytes), s))
    }));
    let mut r = Response::new(body);
    *r.status_mut() = code;
    let h = r.headers_mut();
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    if code == StatusCode::PARTIAL_CONTENT
        && let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{}/{}", end - 1, bridge.len))
    {
        h.insert(header::CONTENT_RANGE, v);
    }
    r
}

/// Один диапазон `bytes=a-b`, `bytes=a-`, `bytes=-n` — полуоткрытый отрезок.
/// Заголовка нет — весь файл; диапазон вне файла или негодный — ошибка (416).
fn parse_range(headers: &HeaderMap, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(value) = headers.get(header::RANGE) else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| ())?;
    let (first, last) = value
        .strip_prefix("bytes=")
        .and_then(|r| r.trim().split_once('-'))
        .ok_or(())?;
    let number = |s: &str| s.parse::<u64>().map_err(|_| ());
    let (start, end) = if first.is_empty() {
        (len.saturating_sub(number(last)?), len)
    } else if last.is_empty() {
        (number(first)?, len)
    } else {
        (number(first)?, len.min(number(last)?.saturating_add(1)))
    };
    if start >= end {
        return Err(());
    }
    Ok(Some((start, end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn found(magnets: &[&str]) -> Vec<String> {
        let magnets: Vec<String> = magnets.iter().map(|m| m.to_string()).collect();
        trackers(HASH, &magnets, false)
    }

    #[test]
    fn infohashes() {
        let hash = parse_hash(HASH).unwrap();
        assert_eq!(hash[..4], [0x01, 0x23, 0x45, 0x67]);
        assert_eq!(hash[16..], [0x01, 0x23, 0x45, 0x67]);
        for bad in ["", &HASH[1..], &format!("{HASH}0"), &HASH.replace('0', "x")] {
            assert_eq!(parse_hash(bad), None, "{bad}");
        }
    }

    #[test]
    fn trackers_of_all_records_without_repeats() {
        assert_eq!(
            found(&[
                "magnet:?xt=urn:btih:X&dn=a&tr=http%3A%2F%2Fa.org%2Fann%3Fx%3D1%26y%3D2&tr=udp://b.org:80",
                "magnet:?xt=urn:btih:X&amp;tr=udp%3A%2F%2Fb.org%3A80&amp;tr=https://c.org/announce",
                "",
                "magnet:?tr=+udp://d.org+",
            ]),
            [
                "http://a.org/ann?x=1&y=2",
                "udp://b.org:80",
                "https://c.org/announce",
                "udp://d.org",
            ]
        );
    }

    #[test]
    fn unusable_trackers_are_dropped() {
        assert!(
            found(&["magnet:?ws=http://a.org/f&xs=http://a.org/f&tr=wss://a.org&tr=&tr=abc&tr=//a.org/ann&tr=ftp://a.org&tr=udp:a"])
                .is_empty()
        );
    }

    #[test]
    fn personal_keys_are_dropped() {
        assert_eq!(
            found(&["magnet:?tr=http://bt.a.org/0123456789abcdef/announce\
                &tr=http://bt.a.org/ann%3Fpk%3D0123456789abcdef0123456789abcdef\
                &tr=http://bt.a.org/ann.php%3F0123456789abcdef\
                &tr=http://bt.a.org/0123456789abcde/announce\
                &tr=http://bt.a.org/announce.php%3Fuk%3D0123456789\
                &tr=http://bt.a.org/announce.php%3Fuk%3D012345678\
                &tr=http://bt.a.org/announce.php%3Fpasskey%3Dabc\
                &tr=udp://a-rather-long-tracker-name.org:1337/announce"]),
            [
                "http://bt.a.org/0123456789abcde/announce",
                "http://bt.a.org/announce.php?uk=012345678",
                "http://bt.a.org/announce.php?passkey=abc",
                "udp://a-rather-long-tracker-name.org:1337/announce",
            ]
        );
    }

    #[test]
    fn local_addresses_are_dropped() {
        let list = [
            "http://127.0.0.1:9117/dev/x",
            "udp://127.0.0.1:80",
            "http://2130706433/dev/x",
            "http://localhost:9117/",
            "udp://LocalHost.:80",
            "http://a.localhost/",
            "http://[::1]:9117/",
            "udp://[::1]:80",
            "http://[::ffff:127.0.0.1]/",
            "http://192.168.1.5/",
            "http://10.0.0.1/",
            "http://169.254.0.1/",
            "http://0.0.0.0/",
            "http://[::]/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
        ];
        for t in list {
            assert!(found(&[&format!("magnet:?tr={t}")]).is_empty(), "{t}");
        }
        let public = [
            "http://retracker.local/announce",
            "udp://1.2.3.4:80",
            "http://[2001:db8::1]/",
        ];
        for t in public {
            assert_eq!(found(&[&format!("magnet:?tr={t}")]), [t]);
        }
    }

    #[test]
    fn ranges() {
        let range = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::RANGE, HeaderValue::from_str(v).unwrap());
            parse_range(&h, 100)
        };
        assert_eq!(parse_range(&HeaderMap::new(), 100), Ok(None));
        assert_eq!(range("bytes=0-"), Ok(Some((0, 100))));
        assert_eq!(range("bytes=99-"), Ok(Some((99, 100))));
        assert_eq!(range("bytes=10-19"), Ok(Some((10, 20))));
        assert_eq!(range("bytes=10-10"), Ok(Some((10, 11))));
        assert_eq!(range("bytes=10-1000"), Ok(Some((10, 100))));
        assert_eq!(range("bytes=10-18446744073709551615"), Ok(Some((10, 100))));
        assert_eq!(range("bytes=-10"), Ok(Some((90, 100))));
        assert_eq!(range("bytes=-1000"), Ok(Some((0, 100))));
        for bad in [
            "bytes=100-",
            "bytes=-0",
            "bytes=20-10",
            "bytes=a-",
            "10-",
            "bytes=-",
            "bytes=5",
        ] {
            assert_eq!(range(bad), Err(()), "{bad}");
        }
    }
}
