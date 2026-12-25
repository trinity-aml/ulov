//! Сверка с эталоном Go (`tests/golden/ffprobe.json`, генератор
//! `tools/fetch-golden`, режим `ffprobe`): `EnsureFFprobe` по сценариям — поиск в
//! PATH и `<data>/bin`, загрузка с поддельного johnvansickle.com. Сверяются
//! итог, ошибка, запросы со всеми заголовками, журнал и дерево корня сценария до
//! и после. Отдельно — то, чего у Go нет: отмена, остатки, два вызова сразу.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use md5::Md5;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use ulov_tracks::ffprobe::{Ffprobe, RELEASES_URL};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct TreeEnt {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    mode: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    link: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Route {
    status: u16,
    body: String,
    file: String,
    location: String,
    gzip: bool,
    cut: bool,
    /// Ответ приходит позже (только здесь).
    #[serde(skip)]
    delay: Duration,
    /// Тело приходит без последних байтов, и соединение висит (только здесь).
    #[serde(skip)]
    stall: bool,
}

#[derive(Deserialize)]
struct SetupEnt {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    link: String,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    platform: String,
    path: String,
    data: String,
    #[serde(default)]
    routes: HashMap<String, Route>,
    #[serde(default)]
    setup: Vec<SetupEnt>,
    ffprobe: String,
    error: String,
    log: Vec<String>,
    requests: Vec<String>,
    before: Option<Vec<TreeEnt>>,
    after: Option<Vec<TreeEnt>>,
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

/// umask эталона. Он общий на процесс, но все тесты этого файла на 022 согласны.
fn umask_022() {
    // SAFETY: umask не трогает память, только маску процесса.
    unsafe {
        libc::umask(0o022);
    }
}

fn body_text(b: &[u8]) -> String {
    match std::str::from_utf8(b) {
        Ok(s) if b.len() <= 256 => s.to_string(),
        _ => {
            let sum: String = Sha256::digest(b)
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect();
            format!("sha256:{sum}:{}", b.len())
        }
    }
}

/// Всё под `root`, как `tree` генератора.
fn tree(root: &Path) -> Vec<TreeEnt> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<TreeEnt>) {
        for item in std::fs::read_dir(dir).unwrap() {
            let p = item.unwrap().path();
            let m = std::fs::symlink_metadata(&p).unwrap();
            let mut t = TreeEnt {
                path: p.strip_prefix(root).unwrap().to_str().unwrap().into(),
                kind: "file".into(),
                mode: format!("{:04o}", m.mode() & 0o7777),
                body: String::new(),
                link: String::new(),
            };
            if m.is_symlink() {
                t.kind = "symlink".into();
                t.link = std::fs::read_link(&p).unwrap().to_str().unwrap().into();
            } else if m.is_dir() {
                t.kind = "dir".into();
                walk(root, &p, out);
            } else {
                t.body = body_text(&std::fs::read(&p).unwrap());
            }
            out.push(t);
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn apply_setup(root: &Path, setup: &[SetupEnt]) {
    for e in setup {
        let p = root.join(&e.path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        match e.kind.as_str() {
            "symlink" => {
                symlink(&e.link, &p).unwrap();
                continue;
            }
            "dir" => std::fs::create_dir_all(&p).unwrap(),
            _ => std::fs::write(&p, &e.body).unwrap(),
        }
        let mode = u32::from_str_radix(&e.mode, 8).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Поддельный сайт: путь — `<хост>/<путь>` настоящего адреса, как в генераторе.
struct Site {
    base: String,
    routes: Mutex<HashMap<String, Route>>,
    seen: Mutex<Vec<String>>,
}

impl Site {
    async fn start() -> Arc<Site> {
        start_log();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = Arc::new(Site {
            base: format!("http://{}/", listener.local_addr().unwrap()),
            routes: Mutex::default(),
            seen: Mutex::default(),
        });
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(site.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        site
    }

    /// Адреса поддельного сайта — обратно в настоящие.
    fn mask(&self, s: &str) -> String {
        s.replace(&self.base, "https://")
    }

    /// Загрузчик, который ходит сюда. PATH пуст.
    fn ffprobe(&self, data: impl Into<PathBuf>) -> Ffprobe {
        let mut f = Ffprobe::new(data);
        f.base = RELEASES_URL.replace("https://", &self.base);
        f.path_var = None;
        f.platform = "linux/amd64".into();
        f
    }

    /// Архив `file` с верной суммой; `change` правит ответы с ней и с ним.
    fn serve(&self, file: &str, change: impl FnOnce(&mut Route, &mut Route)) {
        let packed = std::fs::read(golden_dir().join("ffprobe").join(file)).unwrap();
        let mut sum = Route {
            status: 200,
            body: Md5::digest(packed)
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect(),
            ..Route::default()
        };
        let mut archive = Route {
            status: 200,
            file: file.into(),
            ..Route::default()
        };
        change(&mut sum, &mut archive);
        let url = "johnvansickle.com/ffmpeg/releases/ffmpeg-release-amd64-static.tar.xz";
        *self.routes.lock().unwrap() =
            HashMap::from([(format!("{url}.md5"), sum), (url.into(), archive)]);
    }
}

async fn handle(State(site): State<Arc<Site>>, req: Request) -> Response {
    let key = req.uri().path().trim_start_matches('/').to_string();
    let mut line = format!("{} https://{key}", req.method());
    if let Some(q) = req.uri().query() {
        line = format!("{line}?{q}");
    }
    let mut headers: Vec<_> = req
        .headers()
        .iter()
        .filter(|(k, _)| *k != header::HOST)
        .map(|(k, v)| format!(" | {k}: {}", v.to_str().unwrap()))
        .collect();
    headers.sort();
    line.push_str(&site.mask(&headers.concat()));
    site.seen.lock().unwrap().push(line);

    let Some(r) = site.routes.lock().unwrap().get(&key).cloned() else {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    };
    tokio::time::sleep(r.delay).await;
    let mut body = if r.file.is_empty() {
        r.body.into_bytes()
    } else {
        std::fs::read(golden_dir().join("ffprobe").join(&r.file)).unwrap()
    };
    let mut resp = Response::builder().status(r.status);
    if !r.location.is_empty() {
        resp = resp.header(
            header::LOCATION,
            r.location.replacen("https://", &site.base, 1),
        );
    }
    if r.gzip {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&body).unwrap();
        body = gz.finish().unwrap();
        resp = resp.header(header::CONTENT_ENCODING, "gzip");
    }
    if r.cut {
        resp = resp.header(header::CONTENT_LENGTH, body.len() + 100);
        let part = stream::once(async { Ok(Bytes::from(body)) });
        // Обрыв — чуть позже: иначе не уйдут и заголовки.
        let end = stream::once(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Err(std::io::Error::other("cut"))
        });
        return resp.body(Body::from_stream(part.chain(end))).unwrap();
    }
    if r.stall {
        body.pop();
        let part = stream::once(async { Ok::<_, std::io::Error>(Bytes::from(body)) });
        return resp
            .body(Body::from_stream(part.chain(stream::pending())))
            .unwrap();
    }
    resp.body(Body::from(body)).unwrap()
}

fn cases() -> Vec<Case> {
    serde_json::from_slice(&std::fs::read(golden_dir().join("ffprobe.json")).unwrap()).unwrap()
}

thread_local! {
    /// Журнал теста: каждый идёт в своём потоке, вместе с `ensure`.
    static LOG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct ThreadLog;

impl Write for ThreadLog {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        LOG.with_borrow_mut(|log| log.extend_from_slice(b));
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Строки журнала без времени и уровня, накопленные с прошлого вызова.
fn take_log() -> String {
    String::from_utf8(LOG.take()).unwrap()
}

/// Журнал — один на процесс: подмена его на время одного теста теряет строки,
/// если то же место кода одновременно проходит другой тест.
fn start_log() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing_subscriber::fmt()
            .without_time()
            .with_level(false)
            .with_target(false)
            .with_ansi(false)
            .with_writer(|| ThreadLog)
            .init();
    });
}

/// Номер процесса, которого уже нет.
fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// Ошибки, конец которых — от HTTP-клиента и крейта tar: у Go свой, здесь
/// свой. Сравнивается начало.
fn foreign_error(name: &str) -> Option<&'static str> {
    match name {
        "archive_cut" => Some("download ffprobe: read body: "),
        "archive not-tar.xz" | "archive short.xz" => Some("download ffprobe: tar: "),
        _ => None,
    }
}

#[tokio::test]
async fn ensure_matches_go() {
    umask_022();
    let site = Site::start().await;
    let cases = cases();
    assert!(cases.len() >= 60);

    for c in &cases {
        let name = &c.name;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_str().unwrap().to_string();
        let rel = format!("{}{}", "../".repeat(40), root.trim_start_matches('/'));
        let expand = |s: &str| s.replace("REL", &rel).replace("ROOT", &root);
        let mask = |s: &str| site.mask(&s.replace(&rel, "REL").replace(&root, "ROOT"));

        *site.routes.lock().unwrap() = c.routes.clone();
        site.seen.lock().unwrap().clear();
        apply_setup(tmp.path(), &c.setup);
        assert_eq!(
            tree(tmp.path()),
            c.before.clone().unwrap_or_default(),
            "{name}: до"
        );
        // Остаток распаковки умершего процесса уходит перед загрузкой.
        let leftover = (name == "download").then(|| {
            let p = tmp
                .path()
                .join(format!("data/bin/.ffprobe-{}.0.unpack", dead_pid()));
            std::fs::write(&p, "x").unwrap();
            p
        });

        let mut probe = site.ffprobe(expand(&c.data));
        probe.path_var = Some(expand(&c.path).into());
        probe.platform = c.platform.clone();
        take_log();
        let (found, err) = match probe.ensure().await {
            Ok(p) => (p.to_str().unwrap().to_string(), String::new()),
            Err(e) => (String::new(), mask(&e)),
        };

        // Генератор работает на linux/amd64, и в его текстах — она.
        let on = |s: &str| s.replace("linux/amd64", &c.platform);
        let mut want_found = expand(&c.ffprobe);
        let mut want_err = on(&c.error);
        let mut want_log: Vec<String> = c.log.iter().map(|l| on(l)).collect();
        let mut want = c.after.clone().unwrap_or_default();
        // Отличие от Go: путь — абсолютный и при относительном каталоге данных.
        if want_found.starts_with("..") {
            let abs = std::path::absolute(&want_found).unwrap();
            want_found = abs.to_str().unwrap().into();
        }
        // Отличие от Go: ссылка в никуда заменяется файлом. Go пишет сквозь
        // неё, а если каталога цели нет — удаляет её и отвечает ошибкой.
        if name.starts_with("bin_dangling") {
            let ready = "ROOT/data/bin/ffprobe";
            if name == "bin_dangling_far" {
                assert_eq!(
                    std::mem::take(&mut want_err),
                    format!("download ffprobe: open {ready}: no such file or directory")
                );
                want_log.push(format!("tracks: ffprobe ready at {ready}"));
            } else {
                assert_eq!(c.ffprobe, ready);
                want.retain(|t| t.path != "data/bin/ffprobe" && t.path != "data/bin/missing");
            }
            want_found = expand(ready);
            want.push(TreeEnt {
                path: "data/bin/ffprobe".into(),
                kind: "file".into(),
                mode: "0755".into(),
                body: "#!/bin/sh\necho ffprobe\n".into(),
                link: String::new(),
            });
        }

        assert_eq!(found, want_found, "{name}");
        match foreign_error(name) {
            Some(prefix) => {
                assert!(c.error.starts_with(prefix), "{name}: {}", c.error);
                assert!(err.starts_with(prefix), "{name}: {err}");
            }
            None => assert_eq!(err, want_err, "{name}"),
        }
        // Отличие от Go: на шаге редиректа он ставит Referer — прежний адрес, а
        // wreq своего не добавляет.
        let mut want_requests = c.requests.clone();
        if name.ends_with("_redirected") || name == "archive_redirect" {
            let step = want_requests
                .iter_mut()
                .find(|r| r.contains(" | referer: "))
                .unwrap();
            *step = step
                .split(" | ")
                .filter(|h| !h.starts_with("referer: "))
                .collect::<Vec<_>>()
                .join(" | ");
        }
        assert_eq!(*site.seen.lock().unwrap(), want_requests, "{name}: запросы");
        let mut lines: Vec<String> = take_log().lines().map(mask).collect();
        if let Some(p) = leftover {
            let line = format!("ffprobe: removed a leftover download {}", p.display());
            let at = lines.iter().position(|l| *l == mask(&line)).unwrap();
            lines.remove(at);
        }
        assert_eq!(lines, want_log, "{name}: журнал");
        assert_eq!(tree(tmp.path()), want, "{name}: после");
    }
}

/// Настоящие адреса — те же, что у Go; прочие платформы — его же ошибка.
#[tokio::test]
async fn defaults_and_other_platforms() {
    let probe = Ffprobe::new("/data");
    let go = cases().into_iter().find(|c| c.name == "download").unwrap();
    assert_eq!(probe.base, RELEASES_URL);
    assert!(go.requests[1].starts_with(&format!(
        "GET {RELEASES_URL}/ffmpeg-release-amd64-static.tar.xz | "
    )));
    assert_eq!(probe.path_var, std::env::var_os("PATH"));
    assert_eq!(probe.timeout, Duration::from_secs(600));

    let dir = tempfile::tempdir().unwrap();
    for platform in ["darwin/arm64", "windows/amd64"] {
        let mut probe = Ffprobe::new(dir.path().join("data"));
        probe.path_var = None;
        probe.platform = platform.into();
        let err = probe.ensure().await.unwrap_err();
        assert!(
            err.starts_with(&format!(
                "ffprobe not found and auto-download is not supported on {platform} — "
            )),
            "{err}"
        );
        assert_eq!(tree(dir.path()), []);
    }
}

/// Имена в `<data>/bin`.
fn names(data: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(data.join("bin")) else {
        return Vec::new();
    };
    dir.map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..6000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("не дождались: {what}");
}

/// Отмена посреди загрузки архива не оставляет ничего.
#[tokio::test]
async fn a_canceled_download_leaves_nothing() {
    let site = Site::start().await;
    site.serve("sha256.tar.xz", |_, archive| archive.stall = true);
    let dir = tempfile::tempdir().unwrap();
    let probe = site.ffprobe(dir.path());
    let task = tokio::spawn(async move { probe.ensure().await });
    wait_for("запрос архива", || {
        site.seen.lock().unwrap().len() == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // У недокачанного архива нет имени: и убитый процесс не оставил бы его.
    assert_eq!(names(dir.path()), [""; 0]);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(names(dir.path()), [""; 0]);
}

/// Отмена посреди распаковки: она идёт в своём потоке, останавливается сама,
/// убирает временный файл, и `ffprobe` не появляется.
#[tokio::test]
async fn a_canceled_unpacking_stops_and_leaves_nothing() {
    let site = Site::start().await;
    site.serve("big.tar.xz", |_, _| {});
    let dir = tempfile::tempdir().unwrap();
    let probe = site.ffprobe(dir.path());
    let task = tokio::spawn(async move { probe.ensure().await });
    wait_for("временный файл", || {
        !names(dir.path()).is_empty()
    })
    .await;
    let part = names(dir.path());
    assert!(
        part[0].starts_with(&format!(".ffprobe-{}.", std::process::id()))
            && part[0].ends_with(".unpack"),
        "{part:?}"
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    wait_for("остановка распаковки", || {
        names(dir.path()) != part
    })
    .await;
    assert_eq!(names(dir.path()), [""; 0]);
}

/// Два вызова сразу качают каждый своё и друг другу не мешают.
#[tokio::test]
async fn two_at_once_do_not_clash() {
    let site = Site::start().await;
    site.serve("big.tar.xz", |_, _| {});
    let dir = tempfile::tempdir().unwrap();
    let probe = site.ffprobe(dir.path());
    let (a, b) = tokio::join!(probe.ensure(), probe.ensure());
    let local = dir.path().join("bin/ffprobe");
    assert_eq!((a, b), (Ok(local.clone()), Ok(local.clone())));
    assert_eq!(names(dir.path()), ["ffprobe"]);
    let body = std::fs::read(&local).unwrap();
    assert!(body.len() == 64 << 20 && body.iter().all(|&b| b == 0));
}

/// Срок — один на сумму и архив: каждый ответ по отдельности в него уложился бы.
#[tokio::test]
async fn one_deadline_for_both_requests() {
    let site = Site::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut probe = site.ffprobe(dir.path());
    probe.timeout = Duration::from_secs(1);
    site.serve("sha256.tar.xz", |sum, archive| {
        sum.delay = Duration::from_millis(600);
        archive.delay = Duration::from_millis(600);
    });
    let err = probe.ensure().await.unwrap_err();
    assert!(err.starts_with("download ffprobe: "), "{err}");

    // Срок действует и на тело, которое не кончается.
    site.serve("sha256.tar.xz", |_, archive| archive.stall = true);
    let err = probe.ensure().await.unwrap_err();
    assert!(err.starts_with("download ffprobe: "), "{err}");
    assert_eq!(names(dir.path()), [""; 0]);
}
