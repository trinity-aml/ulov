//! Сверка с эталоном Go (`tests/golden/camoufox.json`, генератор
//! `tools/fetch-golden`, режим `camoufox`): `EnsureCamoufox` по сценариям —
//! поиск в PATH, `~/.cache/camoufox` и кэше Ulov, загрузка через поддельные
//! api.github.com и github.com. Сверяются итог, ошибка, запросы (с Accept и
//! User-Agent у API) и дерево корня сценария до и после.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::*;
use crate::chromepin::tests::{Route, SetupEnt, TreeEnt, apply_setup, dead_pid, tree, umask_022};

#[derive(Deserialize)]
struct FoxCase {
    name: String,
    path: String,
    home: String,
    dir: String,
    routes: Option<HashMap<String, Route>>,
    #[serde(default)]
    setup: Vec<SetupEnt>,
    browser: String,
    error: String,
    requests: Option<Vec<String>>,
    before: Option<Vec<TreeEnt>>,
    after: Option<Vec<TreeEnt>>,
}

struct Site {
    routes: Mutex<HashMap<String, Route>>,
    seen: Mutex<Vec<String>>,
    base: Mutex<String>,
    zips: PathBuf,
}

/// Путь — `<хост>/<путь>` настоящего адреса, как у подмены в генераторе.
async fn handle(State(site): State<Arc<Site>>, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().trim_start_matches('/').to_string();
    let mut line = format!("https://{path}");
    if let Some(q) = uri.query() {
        line = format!("{line}?{q}");
    }
    for (label, name) in [("accept", header::ACCEPT), ("ua", header::USER_AGENT)] {
        if let Some(v) = headers.get(name) {
            line = format!("{line} {label}={}", v.to_str().unwrap());
        }
    }
    site.seen.lock().unwrap().push(line);
    let Some(r) = site.routes.lock().unwrap().get(&path).cloned() else {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    };
    let base = site.base.lock().unwrap().clone();
    let body = if !r.zip.is_empty() {
        std::fs::read(site.zips.join(&r.zip)).unwrap()
    } else if r.status == 200 {
        // Адреса архивов в ответе API — на этот же сервер, как подмена адреса
        // в генераторе: настоящих github.com и objects.githubusercontent.com
        // тест не трогает. Тело ответа с ошибкой идёт в её текст — его не
        // меняем.
        r.body.replace("https://", &format!("{base}/")).into_bytes()
    } else {
        r.body.into_bytes()
    };
    let mut resp = (StatusCode::from_u16(r.status).unwrap(), body).into_response();
    if !r.location.is_empty() {
        let loc = r.location.replacen("https://", &format!("{base}/"), 1);
        resp.headers_mut()
            .insert(header::LOCATION, loc.parse().unwrap());
    }
    resp
}

/// Ошибки, текст которых — от разбора JSON и HTTP-клиента: у Go свой, здесь
/// свой. Сравнивается начало.
fn foreign_error(name: &str) -> Option<&'static str> {
    match name {
        "api_bad_json" | "api_type_error" | "api_empty" | "api_array" => {
            Some("camoufox: decode release: ")
        }
        "asset_empty_url" => Some("camoufox: "),
        _ => None,
    }
}

#[tokio::test]
async fn ensure_matches_go() {
    umask_022();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let cases: Vec<FoxCase> =
        serde_json::from_slice(&std::fs::read(dir.join("camoufox.json")).unwrap()).unwrap();
    assert!(cases.len() >= 30);

    let site = Arc::new(Site {
        routes: Mutex::default(),
        seen: Mutex::default(),
        base: Mutex::default(),
        zips: dir.join("camoufox"),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    *site.base.lock().unwrap() = base.clone();
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(site.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    for c in &cases {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_string_lossy().into_owned();
        let rel = format!("{}{}", "../".repeat(40), root.trim_start_matches('/'));
        let expand = |s: &str| s.replace("REL", &rel).replace("ROOT", &root);
        let mask = |s: &str| {
            s.replace(&root, "ROOT")
                .replace(&format!("{base}/"), "https://")
        };

        *site.routes.lock().unwrap() = c.routes.clone().unwrap_or_default();
        site.seen.lock().unwrap().clear();
        apply_setup(tmp.path(), &c.setup);
        assert_eq!(
            tree(tmp.path()),
            c.before.clone().unwrap_or_default(),
            "{}: до",
            c.name
        );

        // Остатки загрузки умершего процесса уходят перед загрузкой (у Go
        // архив — в системном временном каталоге): после неё дерево — как у Go.
        if c.name == "download" {
            let stage = tmp
                .path()
                .join(format!("cache/jacred/.camoufox-{}.unzip", dead_pid()));
            std::fs::create_dir_all(stage.join("camoufox")).unwrap();
            std::fs::write(stage.join("camoufox/camoufox"), "x").unwrap();
        }
        let home = expand(&c.home);
        let mut fox = Camoufox::new(
            &format!("{base}/api.github.com/repos/daijro/camoufox/releases/latest"),
            PathBuf::from(expand(&c.dir)),
            Some(expand(&c.path).into()),
            (!home.is_empty()).then(|| PathBuf::from(home)),
        );
        (fox.suffix, fox.bin, fox.new_bin) = ("lin.x86_64.zip", "camoufox", "camoucat");
        let (browser, err) = match fox.ensure().await {
            Ok(p) => (mask(&p.to_string_lossy()), String::new()),
            Err(e) => (String::new(), mask(&e)),
        };
        let mut want = c.after.clone().unwrap_or_default();
        let mut want_requests = c.requests.clone().unwrap_or_default();
        let fox_dir = "cache/jacred/camoufox";
        // camoucat — отличие от Go (Go его не знает): в кэше он находится без
        // запросов, а скачанный — годится (и получает права на запуск).
        match c.name.as_str() {
            "cache_camoucat" => {
                assert!(c.error.starts_with("camoufox: github api status 404"));
                assert_eq!(browser, format!("ROOT/{fox_dir}/camoucat"));
                assert_eq!(err, "");
                want_requests.clear();
            }
            "download_camoucat" => {
                assert!(
                    c.error
                        .starts_with("camoufox: binary \"camoufox\" not found")
                );
                assert_eq!(browser, format!("ROOT/{fox_dir}/camoucat"));
                assert_eq!(err, "");
                for t in &mut want {
                    if t.path == format!("{fox_dir}/camoucat") {
                        t.mode = "0755".into();
                    }
                }
            }
            _ => assert_eq!(browser, c.browser, "{}", c.name),
        }
        match foreign_error(&c.name) {
            Some(prefix) => {
                assert!(c.error.starts_with(prefix), "{}: {}", c.name, c.error);
                assert!(err.starts_with(prefix), "{}: {err}", c.name);
            }
            None if c.name.ends_with("camoucat") => {}
            None => assert_eq!(err, c.error, "{}", c.name),
        }
        let seen = site.seen.lock().unwrap().clone();
        assert_eq!(seen, want_requests, "{}: запросы", c.name);

        match c.name.as_str() {
            // Go распаковывает прямо в кэш и оставляет camoufox, записанный до
            // ошибки (следующий запуск взял бы его); здесь кэш не меняется.
            "asset_escape" => want.retain(|t| t.path != format!("{fox_dir}/camoufox")),
            // Остатки прошлой распаковки: верхний уровень архива встаёт на место
            // прежнего целиком (с правами из архива), у Go — поверх, файл в
            // прежних правах, лишнее остаётся.
            "leftovers" => {
                want.retain(|t| t.path != format!("{fox_dir}/defaults/pref/old.js"));
                for t in &mut want {
                    if t.path == format!("{fox_dir}/camoufox-bin") {
                        t.mode = "0755".into();
                    }
                }
            }
            _ => {}
        }
        assert_eq!(tree(tmp.path()), want, "{}: после", c.name);
    }
}

#[test]
fn suffixes_like_go() {
    for (os, arch, want) in [
        ("linux", "x86_64", "lin.x86_64.zip"),
        ("linux", "aarch64", "lin.arm64.zip"),
        ("linux", "x86", "lin.i686.zip"),
        ("macos", "aarch64", "mac.arm64.zip"),
        ("macos", "x86_64", "mac.x86_64.zip"),
        ("windows", "x86_64", "win.x86_64.zip"),
        ("windows", "x86", "win.i686.zip"),
        ("windows", "aarch64", ""),
        ("freebsd", "x86_64", ""),
    ] {
        assert_eq!(asset_suffix(os, arch), want, "{os}/{arch}");
    }
    assert_eq!(binary_name("windows"), "camoufox.exe");
    assert_eq!(binary_name("linux"), "camoufox");
    assert_eq!(new_binary_name("windows"), "camoucat.exe");
    assert_eq!(new_binary_name("linux"), "camoucat");
    for (url, want) in [
        ("https://github.com/a/b.zip", "b.zip"),
        ("https://github.com/a/", "a"),
        ("", "."),
        ("///", "/"),
        ("b.zip", "b.zip"),
    ] {
        assert_eq!(go_base(url), want, "{url:?}");
    }
}

#[tokio::test]
async fn an_unsupported_platform_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut fox = Camoufox::new(
        "http://127.0.0.1:1/",
        dir.path().join("jacred/camoufox"),
        None,
        None,
    );
    fox.suffix = "";
    // Каталог кэша чистится, как у `filepath.Join`.
    // `Path` при сравнении сам пропускает `//` и `.`, поэтому — строки.
    let messy = Camoufox::new("http://127.0.0.1:1/", "/x//y/./z/../w/".into(), None, None);
    assert_eq!(messy.dir().as_os_str(), "/x/y/w");
    let err = fox.ensure().await.unwrap_err();
    assert!(err.starts_with("camoufox: unsupported platform "), "{err}");
    // До проверки платформы — поиск: установленный находится и там.
    std::fs::create_dir_all(dir.path().join("jacred/camoufox")).unwrap();
    std::fs::write(dir.path().join("jacred/camoufox/camoufox"), "x").unwrap();
    assert!(fox.ensure().await.is_ok());
}

/// Остатки загрузок: убираются только свои по имени и только умерших
/// процессов.
#[test]
fn leftovers_of_dead_downloads_go() {
    let dir = tempfile::tempdir().unwrap();
    let dead = dead_pid();
    let me = std::process::id();
    let parent = std::os::unix::process::parent_id();
    let names = [
        format!(".camoufox-{dead}.zip.download"),
        format!(".camoufox-{dead}.unzip"),
        format!(".camoufox-{dead}.0.unpack"),
        format!(".camoufox-{me}.1.unpack"),
        format!(".camoufox-{me}.zip.download"),
        format!(".camoufox-{parent}.unzip"),
        format!(".chrome-{dead}.unzip"),
        format!("camoufox-{dead}.unzip"),
        format!(".camoufox-{dead}.zip"),
        format!(".camoufox-x{dead}.unzip"),
    ];
    for (i, n) in names.iter().enumerate() {
        let p = dir.path().join(n);
        if i % 2 == 1 {
            std::fs::create_dir_all(p.join("defaults")).unwrap();
            std::fs::write(p.join("defaults/x"), "x").unwrap();
        } else {
            std::fs::write(p, "x").unwrap();
        }
    }
    crate::chromepin::sweep_dead_downloads(dir.path(), "camoufox");
    let mut left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    let mut want: Vec<_> = names[3..].to_vec();
    want.sort();
    assert_eq!(left, want);
}
