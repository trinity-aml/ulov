//! Сверка с эталоном Go (`tests/golden/chromepin.json`, генератор
//! `tools/fetch-golden`): `unzip` на тех же архивах и `ensure` против
//! поддельных googlechromelabs.github.io и storage.googleapis.com. После
//! каждого шага сравнивается дерево каталога: пути, тип, права, содержимое.

use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::*;
use crate::unzip::{go_clean, unzip};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct TreeEnt {
    pub(crate) path: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) mode: String,
    #[serde(default)]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) link: String,
}

#[derive(Deserialize)]
struct UnzipCase {
    name: String,
    zip: String,
    error: String,
    tree: Option<Vec<TreeEnt>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Route {
    pub(crate) status: u16,
    #[serde(default)]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) zip: String,
    #[serde(default)]
    pub(crate) location: String,
}

#[derive(Deserialize)]
pub(crate) struct SetupEnt {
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
struct EnsureCase {
    name: String,
    version: String,
    routes: Option<HashMap<String, Route>>,
    #[serde(default)]
    setup: Vec<SetupEnt>,
    browser: String,
    driver: String,
    error: String,
    requests: Option<Vec<String>>,
    before: Option<Vec<TreeEnt>>,
    after: Option<Vec<TreeEnt>>,
}

#[derive(Deserialize)]
struct Golden {
    unzip: Vec<UnzipCase>,
    ensure: Vec<EnsureCase>,
}

fn golden() -> (Golden, PathBuf) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let g = serde_json::from_slice(&std::fs::read(dir.join("chromepin.json")).unwrap()).unwrap();
    (g, dir.join("chromepin"))
}

/// umask эталона. Он общий на процесс, но все тесты крейта на 022 согласны.
pub(crate) fn umask_022() {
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
pub(crate) fn tree(root: &Path) -> Vec<TreeEnt> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<TreeEnt>) {
        for item in std::fs::read_dir(dir).unwrap() {
            let p = item.unwrap().path();
            let m = std::fs::symlink_metadata(&p).unwrap();
            let mut t = TreeEnt {
                path: p.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                kind: String::new(),
                mode: format!("{:04o}", m.mode() & 0o7777),
                body: String::new(),
                link: String::new(),
            };
            if m.file_type().is_symlink() {
                t.kind = "symlink".into();
                t.link = std::fs::read_link(&p)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
            } else if m.is_dir() {
                t.kind = "dir".into();
                walk(root, &p, out);
            } else {
                t.kind = "file".into();
                let set = |mode: u32| {
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap()
                };
                let locked = m.mode() & 0o400 == 0;
                if locked {
                    set(m.mode() & 0o777 | 0o400);
                }
                t.body = body_text(&std::fs::read(&p).unwrap());
                if locked {
                    set(m.mode() & 0o7777);
                }
            }
            out.push(t);
        }
    }
    let mut out = Vec::new();
    if std::fs::symlink_metadata(root).is_ok() {
        walk(root, root, &mut out);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

#[test]
fn unzip_matches_go() {
    umask_022();
    let (g, zips) = golden();
    assert!(g.unzip.len() >= 30);
    for c in &g.unzip {
        let tmp = tempfile::tempdir().unwrap();
        let src = zips.join(if c.zip.is_empty() {
            "missing.zip"
        } else {
            &c.zip
        });
        let err = match unzip(&src, &tmp.path().join("dest")) {
            Ok(()) => String::new(),
            Err(e) => e
                .replace(&*tmp.path().to_string_lossy(), "TMP")
                .replace(&*src.to_string_lossy(), "SRC"),
        };
        // Ошибка самого deflate — своя, у Go в ней ещё и смещение.
        if let Some(go) = c.error.strip_prefix("flate: corrupt input") {
            assert!(go.starts_with(" before offset "), "{}: {}", c.name, c.error);
            assert_eq!(err, "flate: corrupt input", "{}", c.name);
        } else {
            assert_eq!(err, c.error, "{}", c.name);
        }
        let mut want = c.tree.clone().unwrap_or_default();
        let mut got = tree(tmp.path());
        // Сколько байтов оборванного потока декодер успевает выдать до
        // ошибки, у flate Go и miniz_oxide разное (339 и 340 из 1000).
        if c.name == "truncated_deflate" {
            for t in want.iter_mut().chain(got.iter_mut()) {
                t.body.clear();
            }
        }
        assert_eq!(got, want, "{}", c.name);
    }
}

/// Поддельный сайт: путь — `<хост>/<путь>` настоящего адреса.
struct Site {
    routes: Mutex<HashMap<String, Route>>,
    seen: Mutex<Vec<String>>,
    base: Mutex<String>,
    zips: PathBuf,
}

async fn handle(State(site): State<Arc<Site>>, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/').to_string();
    let mut seen = format!("https://{path}");
    if let Some(q) = uri.query() {
        seen = format!("{seen}?{q}");
    }
    site.seen.lock().unwrap().push(seen);
    let Some(r) = site.routes.lock().unwrap().get(&path).cloned() else {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    };
    let body = if r.zip.is_empty() {
        r.body.into_bytes()
    } else {
        std::fs::read(site.zips.join(&r.zip)).unwrap()
    };
    let mut resp = (StatusCode::from_u16(r.status).unwrap(), body).into_response();
    if !r.location.is_empty() {
        let base = site.base.lock().unwrap().clone();
        let loc = r.location.replacen("https://", &format!("{base}/"), 1);
        resp.headers_mut()
            .insert(header::LOCATION, loc.parse().unwrap());
    }
    resp
}

/// Где Rust осознанно расходится с Go: правила применяются к дереву Go с
/// того шага, на котором расхождение появилось, и до конца.
#[derive(Default)]
struct Deviations {
    /// (убрать поддерево, заменить его копией этого поддерева)
    rules: Vec<(String, Option<String>)>,
}

impl Deviations {
    fn apply(&self, tree: &[TreeEnt]) -> Vec<TreeEnt> {
        let under = |p: &str, root: &str| p == root || p.starts_with(&format!("{root}/"));
        let mut out = tree.to_vec();
        for (drop, copy) in &self.rules {
            out.retain(|t| !under(&t.path, drop));
            if let Some(src) = copy {
                let add: Vec<TreeEnt> = out
                    .iter()
                    .filter(|t| under(&t.path, src))
                    .map(|t| TreeEnt {
                        path: format!("{drop}{}", &t.path[src.len()..]),
                        ..t.clone()
                    })
                    .collect();
                out.extend(add);
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }
}

/// Номер только что завершившегося процесса.
pub(crate) fn dead_pid() -> u32 {
    let mut c = std::process::Command::new("true").spawn().unwrap();
    c.wait().unwrap();
    c.id()
}

pub(crate) fn apply_setup(root: &Path, setup: &[SetupEnt]) {
    for e in setup {
        let p = root.join(&e.path);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(p.parent().unwrap())
            .unwrap();
        match e.kind.as_str() {
            "file" => {
                std::fs::write(&p, &e.body).unwrap();
                let mode = u32::from_str_radix(&e.mode, 8).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            "symlink" => std::os::unix::fs::symlink(&e.link, &p).unwrap(),
            "dir" => std::fs::DirBuilder::new()
                .recursive(true)
                .mode(u32::from_str_radix(&e.mode, 8).unwrap())
                .create(&p)
                .unwrap(),
            other => panic!("{other}"),
        }
    }
}

#[tokio::test]
async fn ensure_matches_go() {
    umask_022();
    let (g, zips) = golden();
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join("cache");
    std::fs::create_dir_all(&cache).unwrap();

    let site = Arc::new(Site {
        routes: Mutex::default(),
        seen: Mutex::default(),
        base: Mutex::default(),
        zips,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    *site.base.lock().unwrap() = base.clone();
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(site.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut pin = ChromePin::new(
        &format!("{base}/googlechromelabs.github.io/chrome-for-testing/LATEST_RELEASE_"),
        &format!("{base}/storage.googleapis.com/chrome-for-testing-public"),
        cache.join("jacred").join("chrome-for-testing"),
    );
    (pin.platform, pin.os) = ("linux64", "linux");
    let cache_s = cache.to_string_lossy().into_owned();
    let mask = |s: &str| {
        s.replace(&cache_s, "CACHE")
            .replace(&format!("{base}/"), "https://")
    };
    let inst = |v: &str| format!("jacred/chrome-for-testing/{v}");

    let mut dev = Deviations::default();
    assert!(g.ensure.len() >= 23);
    for c in &g.ensure {
        *site.routes.lock().unwrap() = c.routes.clone().unwrap_or_default();
        site.seen.lock().unwrap().clear();
        apply_setup(&cache, &c.setup);
        let before = c.before.clone().unwrap_or_default();
        assert_eq!(tree(&cache), dev.apply(&before), "{}: до", c.name);
        // Остаток загрузки умершего процесса уходит перед загрузкой (у Go
        // архив — в системном временном каталоге): после неё дерево — как у Go.
        if c.name == "driver_only" {
            let leftover = cache.join(format!(
                "{}/.chromedriver-{}.zip.download",
                inst("157.0.0.1"),
                dead_pid()
            ));
            std::fs::write(leftover, "x").unwrap();
        }

        let got = match pin.ensure(&c.version).await {
            Ok((b, d)) => (
                mask(&b.to_string_lossy()),
                mask(&d.to_string_lossy()),
                String::new(),
            ),
            Err(e) => (String::new(), String::new(), mask(&e)),
        };
        let mut want = (c.browser.clone(), c.driver.clone(), c.error.clone());
        match c.name.as_str() {
            // Go оставляет то, что успел распаковать до записи, которая выходит
            // за каталог; здесь распаковка во временный каталог, и при ошибке
            // кэш не меняется.
            "escape" => dev
                .rules
                .push((format!("{}/chrome-linux64", inst("153.0.0.1")), None)),
            // На месте бинарника каталог: Go не может открыть файл и сдаётся,
            // а здесь каталог архива заменяет прежний целиком.
            "binary_is_a_dir" => {
                assert!(c.error.ends_with("chrome-linux64/chrome: is a directory"));
                want = (
                    format!("CACHE/{}/chrome-linux64/chrome", inst("156.0.0.1")),
                    format!(
                        "CACHE/{}/chromedriver-linux64/chromedriver",
                        inst("156.0.0.1")
                    ),
                    String::new(),
                );
                dev.rules.push((
                    format!("{}/chrome-linux64", inst("156.0.0.1")),
                    Some(format!("{}/chrome-linux64", inst("146.0.7103.92"))),
                ));
            }
            _ => {}
        }
        assert_eq!(got, want, "{}", c.name);
        let seen = site.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            c.requests.clone().unwrap_or_default(),
            "{}: запросы",
            c.name
        );
        let after = c.after.clone().unwrap_or_default();
        assert_eq!(tree(&cache), dev.apply(&after), "{}: после", c.name);
    }
}

/// Распаковка, которая не удалась, не оставляет ни временного каталога, ни
/// следов в каталоге назначения; удачная заменяет верхний уровень целиком.
#[test]
fn staged_unzip_replaces_or_leaves_alone() {
    umask_022();
    let (_, zips) = golden();
    let dest = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dest.path().join("chrome-linux64/old")).unwrap();
    std::fs::write(dest.path().join("keep"), "keep").unwrap();
    let stage = dest.path().join(".x.unzip");
    let err = crate::unzip::unzip_staged(&zips.join("escape-chrome.zip"), dest.path(), &stage)
        .unwrap_err();
    assert_eq!(err, "unzip: entry escapes dest: ../evil");
    let names = |p: &Path| {
        let mut v: Vec<String> = tree(p).into_iter().map(|t| t.path).collect();
        v.sort();
        v
    };
    assert_eq!(
        names(dest.path()),
        ["chrome-linux64", "chrome-linux64/old", "keep"]
    );

    crate::unzip::unzip_staged(&zips.join("chrome-linux64.zip"), dest.path(), &stage).unwrap();
    assert_eq!(
        names(dest.path()),
        [
            "chrome-linux64",
            "chrome-linux64/chrome",
            "chrome-linux64/libEGL.so",
            "chrome-linux64/locales",
            "chrome-linux64/locales/en-US.pak",
            "keep",
        ]
    );
}

#[test]
fn go_clean_like_filepath_clean() {
    for (path, want) in [
        ("", "."),
        (".", "."),
        ("/", "/"),
        ("//", "/"),
        ("a/b/", "a/b"),
        ("a//b", "a/b"),
        ("./a/./b", "a/b"),
        ("a/../b", "b"),
        ("a/..", "."),
        ("../a", "../a"),
        ("../../a/..", "../.."),
        ("/../a", "/a"),
        ("/a/b/../../..", "/"),
        ("a/b/../../../c", "../c"),
        ("..", ".."),
        ("a\\b", "a\\b"),
    ] {
        assert_eq!(
            String::from_utf8(go_clean(path.as_bytes())).unwrap(),
            want,
            "{path:?}"
        );
    }
}

#[test]
fn platforms_like_go() {
    for (os, arch, want) in [
        ("linux", "x86_64", "linux64"),
        ("linux", "aarch64", ""),
        ("macos", "aarch64", "mac-arm64"),
        ("macos", "x86_64", "mac-x64"),
        ("windows", "x86_64", "win64"),
        ("windows", "x86", "win32"),
        ("freebsd", "x86_64", ""),
    ] {
        assert_eq!(platform_for(os, arch), want, "{os}/{arch}");
    }
    let root = Path::new("/c/146.0.1.2");
    assert_eq!(
        binary_paths(root, "mac-arm64", "macos"),
        (
            root.join(
                "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
            ),
            root.join("chromedriver-mac-arm64/chromedriver")
        )
    );
    assert_eq!(
        binary_paths(root, "win64", "windows"),
        (
            root.join("chrome-win64/chrome.exe"),
            root.join("chromedriver-win64/chromedriver.exe")
        )
    );
}

#[tokio::test]
async fn an_unsupported_platform_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut pin = ChromePin::new(
        "http://127.0.0.1:1/",
        "http://127.0.0.1:1",
        dir.path().into(),
    );
    pin.platform = "";
    let err = pin.ensure("146.0.1.2").await.unwrap_err();
    assert!(
        err.starts_with("chrome_version: unsupported platform "),
        "{err}"
    );
    assert_eq!(
        pin.ensure("  ").await.unwrap_err(),
        "chrome_version is empty"
    );
}
