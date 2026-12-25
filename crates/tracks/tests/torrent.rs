//! Анализ раздачи целиком: раздающие — на этой машине (`support/seeder.rs`),
//! вместо `ffprobe` — этот же тест (`fake_ffprobe`), сеть не нужна.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha1::Digest;
use ulov_filedb::tracks::FfStream;
use ulov_tracks::Analyzer;
use ulov_tracks::torrent::{Limits, Options, TorrentAnalyzer};

#[path = "support/seeder.rs"]
mod seeder;

use seeder::{Behavior, PIECE, Seeder, Torrent};

const VIDEO_LEN: usize = 3 * 1024 * 1024 + 123;
/// Видео начинается посреди куска.
const TEXT_LEN: usize = 100_001;

/// Раздача из видео и текста.
struct Seed {
    dir: tempfile::TempDir,
    torrent: Arc<Torrent>,
    infohash: String,
    magnets: Vec<String>,
    peers: Vec<SocketAddr>,
    seeders: Vec<Seeder>,
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = 1u32;
    let next = |_| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x.to_le_bytes()[0]
    };
    (0..len).map(next).collect()
}

/// Раздача с одним хорошим раздающим.
fn seed(video_name: &str) -> Seed {
    seed_with(video_name, [Behavior::default()])
}

fn seed_with(video_name: &str, behaviors: impl IntoIterator<Item = Behavior>) -> Seed {
    let torrent = Arc::new(Torrent::new(&[
        ("about.txt", &noise(TEXT_LEN)),
        (video_name, &noise(VIDEO_LEN)),
    ]));
    let start = |b| Seeder::start(&torrent, b);
    let seeders: Vec<_> = behaviors.into_iter().map(start).collect();
    let infohash = torrent.infohash();
    Seed {
        dir: tempfile::tempdir().unwrap(),
        magnets: vec![format!("magnet:?xt=urn:btih:{infohash}")],
        infohash,
        peers: seeders.iter().map(|s| s.addr).collect(),
        seeders,
        torrent,
    }
}

impl Seed {
    /// Программа, которая зовёт `fake_ffprobe` с адресом файла и командой `what`.
    fn ffprobe(&self, what: &str) -> PathBuf {
        let path = self.dir.path().join(format!("ffprobe-{what}"));
        let video = self.dir.path().join("video");
        std::fs::write(&video, noise(VIDEO_LEN)).unwrap();
        let script = format!(
            "#!/bin/sh\nfor url; do :; done\nexport FAKE_ARGS=\"$*\" FAKE_URL=\"$url\" FAKE_DO={what} \
             FAKE_VIDEO='{}' FAKE_OUT='{}'\n'{}' --exact fake_ffprobe --nocapture >/dev/null 2>\"$FAKE_OUT.err\" \
             || {{ echo ' probe says no ' >&2; exit 1; }}\ncat \"$FAKE_OUT\"\n",
            video.display(),
            path.with_extension("json").display(),
            std::env::current_exe().unwrap().display(),
        );
        write_script(&path, &script);
        path
    }

    /// `ffprobe`, который не кончается. Свой pid он пишет в `hang.pid`.
    fn hanging_ffprobe(&self) -> PathBuf {
        let path = self.dir.path().join("hang");
        let text = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
            self.pid_file().display()
        );
        write_script(&path, &text);
        path
    }

    fn pid_file(&self) -> PathBuf {
        self.dir.path().join("hang.pid")
    }

    /// Ждёт запуска `hanging_ffprobe` и возвращает его каталог в `/proc`.
    async fn hanging_process(&self) -> PathBuf {
        loop {
            let pid = std::fs::read_to_string(self.pid_file()).unwrap_or_default();
            if let Some(pid) = pid.strip_suffix('\n') {
                std::fs::remove_file(self.pid_file()).unwrap();
                return Path::new("/proc").join(pid);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn analyzer(&self, ffprobe: PathBuf, limits: Limits) -> TorrentAnalyzer {
        let opts = Options {
            limits,
            dht: None,
            peers: self.peers.clone(),
            local: true,
        };
        TorrentAnalyzer::new(ffprobe, opts)
    }

    /// Анализ с `ffprobe`, который делает `what`.
    async fn probe(&self, what: &str) -> Result<Vec<FfStream>, String> {
        let analyzer = self.analyzer(self.ffprobe(what), Limits::default());
        analyzer.analyze(&self.infohash, &self.magnets).await
    }

    /// Сколько соединений было у раздающего номер `i`.
    fn connections(&self, i: usize) -> usize {
        self.seeders[i].connections.load(Ordering::SeqCst)
    }

    /// Какие блоки просили у раздающего номер `i`.
    fn asked(&self, i: usize) -> Vec<usize> {
        self.seeders[i].asked.lock().unwrap().clone()
    }
}

fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Запрос к мосту, ответ не прочитан.
fn request(url: &str, method: &str, range: &str) -> TcpStream {
    let (host, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let mut s = TcpStream::connect(host).unwrap();
    let range = match range {
        "" => String::new(),
        r => format!("Range: bytes={r}\r\n"),
    };
    write!(
        s,
        "{method} /{path} HTTP/1.1\r\nHost: {host}\r\n{range}Connection: close\r\n\r\n"
    )
    .unwrap();
    s
}

/// Код, заголовки и тело ответа (всего до `limit` байт).
fn http(url: &str, method: &str, range: &str, limit: usize) -> (u16, String, Vec<u8>) {
    let s = request(url, method, range);
    let mut data = Vec::new();
    s.take(limit as u64).read_to_end(&mut data).unwrap();
    let head = data.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let body = data.split_off(head + 4);
    let head = String::from_utf8(data).unwrap().to_lowercase();
    let code = head.split(' ').nth(1).unwrap().parse().unwrap();
    (code, head, body)
}

/// Не тест: вместо `ffprobe` его запускает скрипт из `Seed::ffprobe`.
#[test]
fn fake_ffprobe() {
    let Ok(what) = std::env::var("FAKE_DO") else {
        return;
    };
    let url = std::env::var("FAKE_URL").unwrap();
    let out = std::env::var("FAKE_OUT").unwrap();
    let video = std::fs::read(std::env::var("FAKE_VIDEO").unwrap()).unwrap();
    let len = video.len();
    let mut json = r#"{"streams":[{"index":1,"codec_name":"ac3","codec_type":"audio","tags":{"language":"rus"}}]}"#;
    match what.as_str() {
        "read" => {
            assert_eq!(
                std::env::var("FAKE_ARGS").unwrap(),
                format!(
                    "-v error -probesize 33554432 -analyzeduration 10000000 \
                     -print_format json -show_streams -i {url}"
                )
            );
            // Незакрытые запросы новым не мешают, на скольких бы ядрах ни шёл тест.
            let _open: Vec<_> = (0..20).map(|_| request(&url, "GET", "0-")).collect();
            // Конец, середина, начало: как ffprobe прыгает по файлу.
            let tail = len - 1000;
            let (code, head, body) = http(&url, "GET", &format!("{tail}-"), usize::MAX);
            assert_eq!((code, &body[..]), (206, &video[tail..]));
            assert!(head.contains(&format!(
                "content-range: bytes {tail}-{}/{len}\r\n",
                len - 1
            )));
            assert!(head.contains("content-length: 1000\r\n"), "{head}");
            let (code, _, body) = http(&url, "GET", "1500000-1700000", usize::MAX);
            assert_eq!((code, &body[..]), (206, &video[1_500_000..=1_700_000]));
            let (code, head, body) = http(&url, "GET", "", 100_000);
            assert_eq!((code, &body[..]), (200, &video[..body.len()]));
            assert!(body.len() > 90_000);
            assert!(
                head.contains(&format!("content-length: {len}\r\n")),
                "{head}"
            );
            assert!(head.contains("accept-ranges: bytes\r\n"), "{head}");
            assert!(!head.contains("content-range"), "{head}");

            let (code, head, body) = http(&url, "HEAD", "", usize::MAX);
            assert_eq!((code, body.len()), (200, 0));
            assert!(
                head.contains(&format!("content-length: {len}\r\n")),
                "{head}"
            );
            let (code, head, _) = http(&url, "GET", &format!("{len}-"), usize::MAX);
            assert_eq!(code, 416);
            assert!(
                head.contains(&format!("content-range: bytes */{len}\r\n")),
                "{head}"
            );
            assert_eq!(http(&url, "POST", "", usize::MAX).0, 405);
        }
        "all" => {
            let (_, _, body) = http(&url, "GET", "", usize::MAX);
            assert!(body == video);
            // Пусть скачается и лишнее, если оно кому-то нужно.
            std::thread::sleep(Duration::from_secs(1));
        }
        "head" => {
            // Соединение открыто, но дальше начала не читается.
            let mut s = request(&url, "GET", "0-");
            s.read_exact(&mut [0; 1000]).unwrap();
            std::thread::sleep(Duration::from_secs(1));
        }
        // Начало прочитано, конец не нужен.
        "leave" => {
            let mut s = request(&url, "GET", "0-");
            s.read_exact(&mut [0; 1000]).unwrap();
            drop(s);
            std::thread::sleep(Duration::from_millis(1500));
        }
        // Запрос брошен до ответа, и снова то же место.
        "again" => {
            let first = request(&url, "GET", "1000000-1001000");
            std::thread::sleep(Duration::from_millis(1100));
            drop(first);
            std::thread::sleep(Duration::from_millis(400));
            let (_, _, body) = http(&url, "GET", "1000000-1001000", usize::MAX);
            assert!(body[..] == video[1_000_000..=1_001_000]);
        }
        "fail" => panic!("fail"),
        "nojson" => json = "<html>",
        "empty" => json = r#"{"streams":[]}"#,
        other => panic!("{other}"),
    }
    std::fs::write(out, json).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_is_probed_over_http() {
    let seed = seed("video.MKV");
    let analyzer = seed.analyzer(seed.ffprobe("read"), Limits::default());
    // Дважды: после анализа раздача убрана, и её можно взять снова.
    for _ in 0..2 {
        let streams = analyzer.analyze(&seed.infohash, &seed.magnets).await;
        let streams = streams.unwrap_or_else(|e| {
            let log = seed.dir.path().join("ffprobe-read.json.err");
            panic!("{e}\n{}", std::fs::read_to_string(log).unwrap_or_default())
        });
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].codec_name, "ac3");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_of_ffprobe() {
    let seed = seed("video.mkv");
    let signal = seed.dir.path().join("signal");
    write_script(&signal, "#!/bin/sh\nkill -SEGV $$\n");
    let quick = Limits {
        probe: Duration::from_millis(700),
        ..Limits::default()
    };
    let cases = [
        (
            seed.ffprobe("fail"),
            Limits::default(),
            "ffprobe: probe says no",
        ),
        (
            seed.ffprobe("empty"),
            Limits::default(),
            "ffprobe returned no streams",
        ),
        (
            seed.ffprobe("nojson"),
            Limits::default(),
            "parse ffprobe output: ",
        ),
        (signal, Limits::default(), "ffprobe: signal: 11"),
        (
            seed.dir.path().join("no-such"),
            Limits::default(),
            "ffprobe: No such file",
        ),
        (seed.hanging_ffprobe(), quick, "ffprobe: signal: killed"),
    ];
    for (ffprobe, limits, expected) in cases {
        let analyzer = seed.analyzer(ffprobe, limits);
        let error = analyzer
            .analyze(&seed.infohash, &seed.magnets)
            .await
            .unwrap_err();
        assert!(error.starts_with(expected), "{error}, expected {expected}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_without_video_or_peers() {
    let mut seed = seed("video.iso");
    let analyzer = seed.analyzer("/no-such".into(), Limits::default());
    let error = analyzer.analyze(&seed.infohash, &seed.magnets).await;
    assert_eq!(error.unwrap_err(), "no video file in torrent");

    // Сведения верны (хеш сошёлся), но раздачи в них нет.
    let info = b"d4:name1:xe".to_vec();
    let empty = Arc::new(Torrent {
        hash: sha1::Sha1::digest(&info).into(),
        info,
        content: vec![0],
    });
    let seeder = Seeder::start(&empty, Behavior::default());
    seed.peers = vec![seeder.addr];
    let analyzer = seed.analyzer("/no-such".into(), Limits::default());
    let error = analyzer.analyze(&empty.infohash(), &[]).await;
    assert_eq!(error.unwrap_err(), "unsupported torrent info");

    // Порт 9 закрыт: сведений о раздаче взять негде.
    seed.peers = vec![([127, 0, 0, 1], 9).into()];
    let limits = Limits {
        metadata: Duration::from_millis(500),
        ..Limits::default()
    };
    let analyzer = seed.analyzer("/no-such".into(), limits);
    let error = analyzer.analyze(&seed.infohash, &seed.magnets).await;
    assert_eq!(
        error.unwrap_err(),
        "metadata timeout: context deadline exceeded"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_and_traffic_are_limited() {
    let seed = seed("video.mkv");
    let limits = Limits {
        traffic: 20 * PIECE as u64,
        ..Limits::default()
    };
    let analyzer = seed.analyzer(seed.ffprobe("all"), limits);
    let error = analyzer.analyze(&seed.infohash, &seed.magnets).await;
    assert_eq!(error.unwrap_err(), "probe download budget exceeded");
    // Отведено на одну раздачу, а не на все сразу, и второй файл не качается:
    // вместе с ним раздача сюда не поместилась бы. Памяти втрое меньше, чем
    // читается, и ничего не приходится качать заново.
    let limits = Limits {
        memory: 1 << 20,
        traffic: VIDEO_LEN as u64 + PIECE as u64,
        ..Limits::default()
    };
    let analyzer = seed.analyzer(seed.ffprobe("all"), limits);
    for _ in 0..2 {
        analyzer
            .analyze(&seed.infohash, &seed.magnets)
            .await
            .unwrap();
    }
}

/// Второй анализ ждёт первого, и ожидание в предел времени не входит. Брошенный
/// анализ очередь освобождает и раздачу за собой убирает.
#[tokio::test(flavor = "multi_thread")]
async fn one_at_a_time() {
    let seed = Arc::new(seed("video.mkv"));
    let limits = Limits {
        total: Duration::from_secs(4),
        ..Limits::default()
    };
    let analyzer = Arc::new(seed.analyzer(seed.hanging_ffprobe(), limits));
    let run = || {
        let (analyzer, seed) = (analyzer.clone(), seed.clone());
        tokio::spawn(async move { analyzer.analyze(&seed.infohash, &seed.magnets).await })
    };

    let first = run();
    let process = seed.hanging_process().await;
    assert!(process.exists());
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let begin = Instant::now();
    let second = run();
    seed.hanging_process().await;
    assert!(!process.exists(), "ffprobe брошенного анализа ещё работает");
    let third = run();
    let error = second.await.unwrap().unwrap_err();
    assert_eq!(error, "context deadline exceeded");
    assert!(begin.elapsed() >= Duration::from_secs(4));
    seed.hanging_process().await;
    let error = third.await.unwrap().unwrap_err();
    assert_eq!(error, "context deadline exceeded");
    assert!(
        begin.elapsed() >= Duration::from_secs(8),
        "{:?}",
        begin.elapsed()
    );

    // После брошенного анализа ту же раздачу можно разобрать.
    let abandoned = run();
    seed.hanging_process().await;
    abandoned.abort();
    std::fs::copy(seed.ffprobe("all"), seed.hanging_ffprobe()).unwrap();
    assert_eq!(run().await.unwrap().unwrap().len(), 1);
}

/// Качается только прочитанное и немного вперёд.
#[tokio::test(flavor = "multi_thread")]
async fn only_what_is_read_is_downloaded() {
    let seed = seed("video.mkv");
    seed.probe("head").await.unwrap();
    let mut asked = seed.asked(0);
    let count = asked.len() * (16 << 10);
    // Вместе с тем, что осело в буферах сокета, — около 2 МБ из 3.
    assert!((512 << 10..VIDEO_LEN).contains(&count), "{count}");
    // По порядку и без повторов, с начала видео.
    assert_eq!(asked[0], TEXT_LEN / (16 << 10) * (16 << 10));
    asked.dedup();
    assert!(asked.is_sorted());
    assert_eq!(asked.len() * (16 << 10), count);
}

#[tokio::test(flavor = "multi_thread")]
async fn kinds_of_connections() {
    // Тот, кто понимает и то и другое, получает шифрованное.
    let kinds = [
        (false, Some(true)),
        (false, Some(false)),
        (false, None),
        (true, None),
    ];
    for (utp, encrypted) in kinds {
        let behavior = Behavior {
            utp,
            encrypted,
            ..Default::default()
        };
        let seed = seed_with("video.mkv", [behavior]);
        let result = seed.probe("all").await;
        assert!(result.is_ok(), "{utp} {encrypted:?}: {result:?}");
        assert_eq!(seed.connections(0), 1);
        let count = seed.seeders[0].encrypted.load(Ordering::SeqCst);
        assert_eq!(count, usize::from(encrypted != Some(false)));
    }
}

/// Раздающий со странностями: обрывки и непрошеное пропускаются, `Choke`
/// соблюдается.
#[tokio::test(flavor = "multi_thread")]
async fn an_odd_peer() {
    let behavior = Behavior {
        odd: true,
        ..Default::default()
    };
    let seed = seed_with("video.mkv", [behavior]);
    seed.probe("all").await.unwrap();
    assert_eq!(seed.connections(0), 1);
}

/// Ушёл читатель — его блоки больше не качаются.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_request_stops_the_download() {
    let behavior = Behavior {
        delay: Duration::from_millis(20),
        ..Default::default()
    };
    let seed = seed_with("video.mkv", [behavior]);
    seed.probe("leave").await.unwrap();
    // Из 32 блоков, которые просились бы вперёд.
    let count = seed.asked(0).len();
    assert!(count < 25, "{count}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_block_is_asked_again_only_if_it_did_not_come() {
    // Блок отменён, но пришёл: второй раз его не просят.
    let behavior = Behavior {
        delay: Duration::from_millis(1200),
        ..Default::default()
    };
    let late = seed_with("video.mkv", [behavior.clone()]);
    // Отменён и не пришёл: просят снова и сразу — участник не виноват.
    let cancels = Behavior {
        cancels: true,
        ..behavior
    };
    let cancelled = seed_with("video.mkv", [cancels]);
    let begin = Instant::now();
    let (a, b) = tokio::join!(late.probe("again"), cancelled.probe("again"));
    a.unwrap();
    b.unwrap();
    assert!(begin.elapsed() < Duration::from_secs(6));
    let block = 1_000_000 + TEXT_LEN;
    let block = block - block % (16 << 10);
    assert_eq!(late.asked(0), [block]);
    assert_eq!(cancelled.asked(0), [block; 2]);
}

/// Раздающий, который портит блоки, находится и больше не нужен; `ffprobe`
/// запускается снова и читает уже верное.
#[tokio::test(flavor = "multi_thread")]
async fn corrupted_pieces_are_downloaded_again() {
    let bad = Behavior {
        corrupt: true,
        ..Default::default()
    };
    let seed = seed_with("video.mkv", [bad.clone(), Behavior::default()]);
    seed.probe("all").await.unwrap();
    assert_eq!((seed.connections(0), seed.connections(1)), (1, 1));
    let blocks = seed.torrent.content.len().div_ceil(16 << 10);
    assert!(seed.asked(0).len() < blocks, "{}", seed.asked(0).len());

    // Больше никого нет — и ждать нечего, кроме предела времени.
    let seed = seed_with("video.mkv", [bad]);
    let limits = Limits {
        // Дольше паузы перед новым соединением.
        probe: Duration::from_secs(4),
        ..Limits::default()
    };
    let analyzer = seed.analyzer(seed.ffprobe("all"), limits);
    let error = analyzer.analyze(&seed.infohash, &seed.magnets).await;
    assert_eq!(error.unwrap_err(), "ffprobe: signal: killed");
    assert_eq!(seed.connections(0), 1, "с испортившим не соединяются снова");
}

/// Раздающий пропал посреди загрузки: с ним соединяются снова.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_peer_is_connected_again() {
    let behavior = Behavior {
        drop_after: 150,
        ..Default::default()
    };
    let seed = seed_with("video.mkv", [behavior]);
    seed.probe("all").await.unwrap();
    assert_eq!(seed.connections(0), 2);
}

/// Молчащие раздающие, сколько бы их ни было, задерживают загрузку на секунду.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_peer_does_not_stall_the_download() {
    let silent = Behavior {
        silent: true,
        ..Default::default()
    };
    // Не слишком быстр: молчащие успевают взять самые нужные блоки.
    let good = Behavior {
        delay: Duration::from_millis(5),
        ..Default::default()
    };
    let mut times = Vec::new();
    for peers in [
        vec![good.clone()],
        vec![silent.clone(), silent.clone(), silent, good],
    ] {
        let seed = seed_with("video.mkv", peers);
        let begin = Instant::now();
        seed.probe("all").await.unwrap();
        times.push(begin.elapsed());
        if times.len() == 2 {
            let asked = seed.asked(0).len();
            assert!((1..=8).contains(&asked), "{asked}");
        }
    }
    // Время сравнивается с такой же загрузкой: нагрузка влияет на обе.
    assert!(times[1] < times[0] + Duration::from_secs(2), "{times:?}");
}

/// Сведения о раздаче — от того, у кого они верны; куски — от того, у кого они
/// есть; второй раздающий известен только от первого.
#[tokio::test(flavor = "multi_thread")]
async fn info_and_peers_come_from_peers() {
    let mut seed = seed("video.mkv");
    let helper = |info, pex| Behavior {
        info,
        pieces: false,
        pex,
        ..Default::default()
    };
    let known = vec![seed.peers[0]];
    let mut good = helper(Some(true), known.clone());
    // Испорченные сведения приходят раньше верных.
    good.info_delay = Duration::from_millis(100);
    let peers = [helper(None, known), helper(Some(false), vec![]), good];
    let peers = peers.map(|b| Seeder::start(&seed.torrent, b));
    seed.peers = peers.iter().map(|p| p.addr).collect();
    seed.probe("all").await.unwrap();
    assert_eq!(seed.connections(0), 1);
}

/// Участники — от трекеров из magnet.
#[tokio::test(flavor = "multi_thread")]
async fn peers_come_from_trackers() {
    let mut seed = seed("video.mkv");
    let tracker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tracker.local_addr().unwrap().port();
    let peer = seed.peers.remove(0).port().to_be_bytes();
    let serve = std::thread::spawn(move || {
        let (mut s, _) = tracker.accept().unwrap();
        let mut request = [0; 4096];
        let n = s.read(&mut request).unwrap();
        let body = [b"d5:peers6:\x7f\0\0\x01", &peer[..], b"e"].concat();
        write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        s.write_all(&body).unwrap();
        String::from_utf8_lossy(&request[..n]).into_owned()
    });
    seed.magnets = vec![format!("magnet:?tr=http://127.0.0.1:{port}/announce")];
    seed.probe("all").await.unwrap();
    let request = serve.join().unwrap();
    assert!(
        request.starts_with("GET /announce?info_hash=%"),
        "{request}"
    );
}

/// Каталог с файлом известных узлов DHT: в нём один `node`.
fn dht_dir(seed: &Seed, node: SocketAddr) -> PathBuf {
    let dir = seed.dir.path().join("dht");
    std::fs::create_dir(&dir).unwrap();
    let id = "0".repeat(40);
    let known = format!(r#"{{"local_id":"{id}","nodes":["{node}"]}}"#);
    std::fs::write(dir.join(".mtorrent_dht"), known).unwrap();
    dir
}

/// Участники — от DHT: раздающего знает узел из файла. Узел потом остаётся в
/// файле, а к нему добавляются узлы, с которых начинают все.
#[tokio::test(flavor = "local")]
async fn peers_come_from_dht() {
    let seed = seed("video.mkv");
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let (sink, source, driver) = mtorrent_dht::setup_udp(socket);
    let (outbound, inbound, router) = mtorrent_dht::setup_queries(sink, source, None);
    let own = seed.dir.path().join("node");
    std::fs::create_dir(&own).unwrap();
    let mut node = mtorrent_dht::Processor::new(own, outbound, None);
    node.set_bootstrap_nodes(Vec::new());
    let (commands, queue) = mtorrent_dht::setup_commands();
    // Узел запоминает, что раздача есть у него самого, на порту раздающего.
    let (callback, _found) = tokio::sync::mpsc::channel(1);
    let command = mtorrent_dht::Command::FindPeers {
        info_hash: seed.torrent.hash,
        callback,
        local_peer_port: seed.peers[0].port(),
    };
    assert!(commands.send(command).await.is_ok());

    let dht = dht_dir(&seed, addr);
    // Сначала узлов нет совсем — поиск начинается заново, когда они появятся.
    let file = dht.join(".mtorrent_dht");
    let known = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, known.replace(&format!("\"{addr}\""), "")).unwrap();
    let fix = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        std::fs::write(&file, known).unwrap();
        std::future::pending::<()>().await;
    };
    let opts = Options {
        local: true,
        dht: Some(dht.clone()),
        ..Default::default()
    };
    let analyzer = TorrentAnalyzer::new(seed.ffprobe("all"), opts);
    tokio::select! {
        r = analyzer.analyze(&seed.infohash, &seed.magnets) => { r.unwrap(); }
        () = fix => unreachable!(),
        () = driver.run() => unreachable!(),
        () = router.run() => unreachable!(),
        () = node.run(inbound, queue) => unreachable!(),
    }
    assert_eq!(seed.connections(0), 1);
    // Поток клиента кончается чуть позже анализа.
    let wanted = [addr.to_string(), "dht.libtorrent.org:25401".into()];
    let known = || std::fs::read_to_string(dht.join(".mtorrent_dht")).unwrap();
    while !wanted.iter().all(|w| known().contains(w)) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Вложенные списки от участника и от узла DHT процесс не роняют: библиотека
/// разбирает их рекурсивно, и обычного стека потока не хватило бы.
#[tokio::test(flavor = "multi_thread")]
async fn deeply_nested_messages() {
    let deep = Behavior {
        deep: true,
        encrypted: Some(false),
        ..Default::default()
    };
    let slow = Behavior {
        delay: Duration::from_millis(5),
        ..Default::default()
    };
    let seed = seed_with("video.mkv", [deep, slow]);

    let node = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let dht = dht_dir(&seed, node.local_addr().unwrap());
    let answer = async {
        let mut buf = [0; 2000];
        let (_, from) = node.recv_from(&mut buf).await.unwrap();
        let packet = [&b"d1:a"[..], &vec![b'l'; 65_000]].concat();
        node.send_to(&packet, from).await.unwrap();
    };
    let opts = Options {
        peers: seed.peers.clone(),
        local: true,
        dht: Some(dht),
        ..Default::default()
    };
    let analyzer = TorrentAnalyzer::new(seed.ffprobe("all"), opts);
    let (result, ()) = tokio::join!(analyzer.analyze(&seed.infohash, &seed.magnets), answer);
    result.unwrap();
    assert_eq!(seed.connections(0), 1);
}
