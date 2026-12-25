//! Супервизор на поддельной службе: это тот же тестовый бинарник, запущенный
//! с одним тестом (`fake_service_main`) через скрипт-обёртку. Он читает порт
//! из `init.yaml` в рабочем каталоге, как настоящая служба, и на каждый `/v1`
//! отвечает тем, что видит о себе: pid, рабочий каталог, `TMPDIR`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::routing::post;
use ulov_config::FlareSolverrGoConfig;

use super::*;
use crate::flare::V1Request;

const FAKE_ENV: &str = "ULOV_FAKE_FLARE";

/// Поддельная служба. В обычном прогоне ничего не делает.
#[tokio::test]
async fn fake_service_main() {
    if std::env::var_os(FAKE_ENV).is_none() {
        return;
    }
    let yaml = std::fs::read_to_string("init.yaml").expect("init.yaml в рабочем каталоге");
    let port: u16 = yaml
        .lines()
        .find_map(|l| l.strip_prefix("port: "))
        .expect("port в init.yaml")
        .trim()
        .parse()
        .unwrap();
    let me = serde_json::json!({
        "pid": std::process::id(),
        "cwd": std::env::current_dir().unwrap(),
        "tmpdir": std::env::var("TMPDIR").unwrap_or_default(),
        "yaml": yaml,
    })
    .to_string();
    let reply = serde_json::json!({
        "status": "ok",
        "message": "",
        "solution": {"url": "", "status": 200, "response": me, "cookies": [], "userAgent": "Fake"}
    })
    .to_string();
    let app = axum::Router::new().route("/v1", post(move || async move { reply }));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    axum::serve(listener, app).await.unwrap();
}

/// Скрипт, который запускает поддельную службу; аргументы (`-host`, `-port`)
/// он отбрасывает — порт служба берёт из `init.yaml`.
fn fake_binary(dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let script = dir.join("flaresolverr-go");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n{FAKE_ENV}=1 exec '{}' --exact flareproc::tests::fake_service_main --nocapture --test-threads=1\n",
            exe.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

fn headless() -> FlareSolverrGoConfig {
    FlareSolverrGoConfig {
        headless: Some(true),
        ..FlareSolverrGoConfig::default()
    }
}

/// Загрузчики без сети: CloakBrowser, Chrome for Testing и Camoufox — только
/// из кэша (у Camoufox нет ни PATH, ни домашнего каталога).
fn offline(dir: &Path) -> BrowserDownloads {
    BrowserDownloads {
        cloak: CloakBrowser::new("http://127.0.0.1:1", dir.join("cache")),
        chrome: ChromePin::new(
            "http://127.0.0.1:1/LATEST_RELEASE_",
            "http://127.0.0.1:1",
            dir.join("cft"),
        ),
        camoufox: Camoufox::new(
            "http://127.0.0.1:1/latest",
            dir.join("camoufox"),
            Some(std::ffi::OsString::new()),
            None,
        ),
    }
}

fn get() -> V1Request {
    V1Request {
        cmd: "request.get".into(),
        url: "https://example.org/".into(),
        ..V1Request::default()
    }
}

/// Что служба сказала о себе.
async fn ask(p: &FlareProcess) -> serde_json::Value {
    let r = p.request(get(), Duration::from_secs(20)).await;
    assert_eq!(r.status, "ok", "{}", r.message);
    serde_json::from_str(&r.solution.unwrap().response).unwrap()
}

fn gone(pid: u64) -> bool {
    !alive(pid as u32)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_lazily_restarts_and_stops_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let p = FlareProcess::with(
        &headless(),
        Some(fake_binary(dir.path())),
        work.clone(),
        offline(dir.path()),
    );
    assert_eq!(
        p.pid().await,
        None,
        "до первого запроса служба не запускается"
    );

    let a = ask(&p).await;
    let pid_a = a["pid"].as_u64().unwrap();
    assert_eq!(a["cwd"], work.to_string_lossy().as_ref());
    assert_eq!(a["tmpdir"], p.run_dir(1).to_string_lossy().as_ref());
    assert!(a["yaml"].as_str().unwrap().contains("headless: true"));
    assert_eq!(
        ask(&p).await["pid"],
        pid_a,
        "второй запрос запустил вторую службу"
    );

    // Пересоздание: старая остановлена, её TMPDIR удалён, новая — при запросе.
    assert!(p.recycle("test").await);
    assert!(gone(pid_a), "старая служба жива");
    assert!(!p.run_dir(1).exists());
    assert_eq!(p.pid().await, None);
    let b = ask(&p).await;
    let pid_b = b["pid"].as_u64().unwrap();
    assert_ne!(pid_b, pid_a);
    assert_eq!(b["tmpdir"], p.run_dir(2).to_string_lossy().as_ref());

    // Умерла сама — следующий запрос запускает новую.
    signal(pid_b as u32, false, Signal::Kill);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pid_c = ask(&p).await["pid"].as_u64().unwrap();
    assert_ne!(pid_c, pid_b);
    assert!(!p.run_dir(2).exists(), "TMPDIR умершей службы остался");

    // Остановка: служба погашена, новые запросы и пересоздание отклоняются.
    p.close().await;
    assert!(gone(pid_c));
    assert!(!p.run_dir(3).exists());
    let r = p.request(get(), Duration::from_secs(5)).await;
    assert!(r.message.contains("shutting down"), "{}", r.message);
    assert!(!p.recycle("after close").await);
}

/// У собранного Ulov каталог данных относительный (`Data`), а служба
/// запускается в своём рабочем каталоге. Относительный `TMPDIR` указал бы там
/// в никуда: в живом прогоне 2026-12-19 Chrome не смог распаковать
/// расширения, и ни один вход не состоялся. Пути отсчитываются от каталога
/// Ulov, как у Go, где служба работает внутри процесса.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relative_paths_are_anchored_at_our_directory() {
    // Тесты идут в каталоге крейта: оттуда путь к временному каталогу
    // относительный.
    let dir = tempfile::tempdir_in(".").unwrap();
    let rel = PathBuf::from(dir.path().file_name().unwrap());
    fake_binary(dir.path());
    let p = FlareProcess::with(
        &headless(),
        Some(rel.join("flaresolverr-go")),
        rel.join("work"),
        offline(dir.path()),
    );
    let a = ask(&p).await;
    let work = std::env::current_dir().unwrap().join(&rel).join("work");
    assert_eq!(a["cwd"], work.to_string_lossy().as_ref());
    assert_eq!(a["tmpdir"], p.run_dir(1).to_string_lossy().as_ref());
    p.close().await;
}

/// Chrome кладёт в `TMPDIR` сокет `SingletonSocket`
/// (`$TMPDIR/.org.chromium.Chromium.XXXXXX/SingletonSocket`), и путь к
/// unix-сокету не длиннее 107 байт. Каталог запуска не зависит от глубины
/// каталога Ulov, а каталоги умерших процессов убираются при запуске.
#[test]
fn run_dirs_are_short_and_dead_ones_are_swept() {
    let dir = tempfile::tempdir().unwrap();
    let deep = dir.path().join("a".repeat(120)).join("Data");
    let p = FlareProcess::with(&headless(), None, deep, offline(dir.path()));
    let run = p.run_dir(123);
    let socket = run.join(".org.chromium.Chromium.XXXXXX/SingletonSocket");
    assert!(socket.as_os_str().len() <= 107, "{}", socket.display());
    assert!(run.starts_with(std::env::temp_dir()), "{}", run.display());

    // pid 0 не бывает у процесса: каталог «умершего» Ulov.
    let dead = std::env::temp_dir().join(format!("{RUN_DIR_PREFIX}0-1.1"));
    let mine = p.run_dir(1);
    make_private_dir(&dead).unwrap();
    make_private_dir(&mine).unwrap();
    let _again = FlareProcess::with(&headless(), None, dir.path().join("w"), offline(dir.path()));
    assert!(!dead.exists(), "каталог умершего процесса остался");
    assert!(mine.exists(), "удалён каталог живого процесса");
    let _ = std::fs::remove_dir_all(&mine);
}

#[tokio::test]
async fn nothing_to_recycle_before_the_first_start() {
    let dir = tempfile::tempdir().unwrap();
    let p = FlareProcess::with(
        &headless(),
        Some(fake_binary(dir.path())),
        dir.path().join("w"),
        offline(dir.path()),
    );
    assert!(!p.recycle("idle").await);
}

#[tokio::test]
async fn a_missing_binary_is_an_error_response() {
    let dir = tempfile::tempdir().unwrap();
    let p = FlareProcess::with(&headless(), None, dir.path().join("w"), offline(dir.path()));
    let r = p.request(get(), Duration::from_secs(5)).await;
    assert_eq!(r.status, "error");
    assert!(r.message.contains(BINARY_ENV), "{}", r.message);

    let p = FlareProcess::with(
        &headless(),
        Some(dir.path().join("no-such-binary")),
        dir.path().join("w"),
        offline(dir.path()),
    );
    let r = p.request(get(), Duration::from_secs(5)).await;
    assert!(r.message.contains("start"), "{}", r.message);
    assert!(!p.run_dir(1).exists(), "TMPDIR неудачного запуска остался");
}

/// Служба не должна читать переменные, которыми перекрывается её init.yaml,
/// и запускается в своём каталоге со своим TMPDIR.
#[test]
fn the_command_isolates_the_service() {
    let p = FlareProcess::with(
        &headless(),
        None,
        PathBuf::from("/w"),
        BrowserDownloads::default(),
    );
    let cmd = p.command(
        Path::new("/bin/flaresolverr-go"),
        4321,
        Path::new("/w/tmp/7"),
        Some(":99"),
    );
    let std = cmd.as_std();
    assert_eq!(std.get_current_dir(), Some(Path::new("/w")));
    let args: Vec<_> = std
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["-host", "127.0.0.1", "-port", "4321"]);
    let envs: std::collections::HashMap<String, Option<String>> = std
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    for k in SERVICE_ENV {
        assert_eq!(envs.get(k), Some(&None), "{k} не убрана");
    }
    for k in ["HEADLESS", "BROWSER_TIMEZONE", "BROWSER_LANGUAGE"] {
        assert!(SERVICE_ENV.contains(&k), "{k}");
    }
    assert_eq!(envs["TMPDIR"].as_deref(), Some("/w/tmp/7"));
    assert_eq!(envs["DISPLAY"].as_deref(), Some(":99"));
}

#[test]
fn service_yaml_quotes_paths() {
    let s = BrowserSetup {
        backend: String::new(),
        browser_path: r#"/opt/my "chrome"\bin"#.into(),
        driver_path: String::new(),
        headless: false,
        driver_auto_download: true,
    };
    let y = service_yaml(&s, 8199);
    for line in [
        "host: \"127.0.0.1\"",
        "port: 8199",
        "browser_backend: \"auto\"",
        r#"browser_path: "/opt/my \"chrome\"\\bin""#,
        "driver_path: \"\"",
        "driver_auto_download: true",
        "headless: false",
        "log_level: \"info\"",
    ] {
        assert!(y.lines().any(|l| l == line), "нет строки {line:?} в\n{y}");
    }
}

#[tokio::test]
async fn cloakbrowser_becomes_chromedriver_with_its_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let tag = cache.join("chromium-v146.0.7680.177.5");
    std::fs::create_dir_all(&tag).unwrap();
    std::fs::write(tag.join("chrome"), "x").unwrap();
    std::fs::write(tag.join("chromedriver"), "x").unwrap();
    let cfg = FlareSolverrGoConfig {
        browser_backend: " CloakBrowser ".into(),
        browser_path: "/stale/chrome".into(),
        headless: Some(false),
        ..FlareSolverrGoConfig::default()
    };
    // GitHub недоступен — берётся установка из кэша.
    let dl = BrowserDownloads {
        cloak: CloakBrowser::new("http://127.0.0.1:1", cache.clone()),
        ..offline(dir.path())
    };
    let s = resolve_browser(&cfg, &dl).await;
    assert_eq!(s.backend, "chromedriver");
    assert_eq!(PathBuf::from(&s.browser_path), tag.join("chrome"));
    assert_eq!(PathBuf::from(&s.driver_path), tag.join("chromedriver"));
    assert!(!s.driver_auto_download && !s.headless);

    // Ни сети, ни кэша — обычный Chrome: путь браузера сброшен, драйвер свой.
    let cfg = FlareSolverrGoConfig {
        driver_path: "/usr/bin/chromedriver".into(),
        ..cfg
    };
    let s = resolve_browser(&cfg, &offline(&dir.path().join("empty"))).await;
    assert_eq!(s.backend, "chromedriver");
    assert_eq!(s.browser_path, "");
    assert_eq!(s.driver_path, "/usr/bin/chromedriver");
    assert!(!s.driver_auto_download);
}

#[tokio::test]
async fn other_backends_pass_through() {
    let dir = tempfile::tempdir().unwrap();
    let s = resolve_browser(&FlareSolverrGoConfig::default(), &offline(dir.path())).await;
    assert_eq!(
        s,
        BrowserSetup {
            backend: String::new(),
            browser_path: String::new(),
            driver_path: String::new(),
            headless: true,
            driver_auto_download: true,
        }
    );
    let cfg = FlareSolverrGoConfig {
        browser_backend: "geckodriver".into(),
        browser_path: "/opt/camoufox/camoufox".into(),
        ..FlareSolverrGoConfig::default()
    };
    let s = resolve_browser(&cfg, &offline(dir.path())).await;
    assert_eq!(
        (s.backend.as_str(), s.browser_path.as_str()),
        ("geckodriver", "/opt/camoufox/camoufox")
    );

    // Относительный путь с каталогом — от каталога Ulov; голое имя
    // остаётся: его ищут в PATH.
    let cfg = FlareSolverrGoConfig {
        browser_backend: "chromedriver".into(),
        browser_path: "bin/chrome".into(),
        driver_path: "chromedriver".into(),
        ..FlareSolverrGoConfig::default()
    };
    let s = resolve_browser(&cfg, &offline(dir.path())).await;
    let here = std::env::current_dir().unwrap();
    assert_eq!(s.browser_path, here.join("bin/chrome").to_string_lossy());
    assert_eq!(s.driver_path, "chromedriver");
}

/// Установка Chrome for Testing в кэше `offline`: сеть для неё не нужна.
fn cached_cft(dir: &Path, full: &str) -> (String, String) {
    let root = dir.join("cft").join(full);
    let b = root.join("chrome-linux64/chrome");
    let d = root.join("chromedriver-linux64/chromedriver");
    for p in [&b, &d] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }
    (
        b.to_string_lossy().into_owned(),
        d.to_string_lossy().into_owned(),
    )
}

#[tokio::test]
async fn chrome_version_fills_the_paths_that_are_not_set() {
    let dir = tempfile::tempdir().unwrap();
    let mut dl = offline(dir.path());
    (dl.chrome.platform, dl.chrome.os) = ("linux64", "linux");
    let (b, d) = cached_cft(dir.path(), "146.0.7103.92");
    let pin = |cfg: FlareSolverrGoConfig| FlareSolverrGoConfig {
        chrome_version: " 146.0.7103.92 ".into(),
        ..cfg
    };
    let paths = |s: &BrowserSetup| {
        (
            s.browser_path.clone(),
            s.driver_path.clone(),
            s.driver_auto_download,
        )
    };

    // Ничего не задано — оба закреплённых, драйвер служба не качает.
    let s = resolve_browser(&pin(FlareSolverrGoConfig::default()), &dl).await;
    assert_eq!(paths(&s), (b.clone(), d.clone(), false));
    assert_eq!(s.backend, "");

    // Явный путь главнее закреплённого — у браузера и у драйвера по отдельности.
    let cfg = pin(FlareSolverrGoConfig {
        browser_path: "/opt/chrome".into(),
        ..FlareSolverrGoConfig::default()
    });
    let s = resolve_browser(&cfg, &dl).await;
    assert_eq!(paths(&s), ("/opt/chrome".into(), d.clone(), false));
    let cfg = pin(FlareSolverrGoConfig {
        driver_path: "/opt/chromedriver".into(),
        ..FlareSolverrGoConfig::default()
    });
    let s = resolve_browser(&cfg, &dl).await;
    assert_eq!(paths(&s), (b.clone(), "/opt/chromedriver".into(), false));
    // Путь из пробелов — тоже явный: Go сравнивает с "" без обрезки.
    let cfg = pin(FlareSolverrGoConfig {
        browser_path: "  ".into(),
        ..FlareSolverrGoConfig::default()
    });
    let s = resolve_browser(&cfg, &dl).await;
    assert_eq!(paths(&s), ("  ".into(), d.clone(), false));

    // CloakBrowser главнее закреплённого...
    let tag = dir.path().join("cache").join("chromium-v146.0.7680.177.5");
    std::fs::create_dir_all(&tag).unwrap();
    std::fs::write(tag.join("chrome"), "x").unwrap();
    std::fs::write(tag.join("chromedriver"), "x").unwrap();
    let cloak = pin(FlareSolverrGoConfig {
        browser_backend: "cloakbrowser".into(),
        ..FlareSolverrGoConfig::default()
    });
    let s = resolve_browser(&cloak, &dl).await;
    let cloaked = (
        tag.join("chrome").to_string_lossy().into_owned(),
        tag.join("chromedriver").to_string_lossy().into_owned(),
        false,
    );
    assert_eq!(paths(&s), cloaked);
    // ...а когда он не вышел, вместо обычного Chrome — закреплённый.
    std::fs::remove_dir_all(&tag).unwrap();
    let s = resolve_browser(&cloak, &dl).await;
    assert_eq!(s.backend, "chromedriver");
    assert_eq!(paths(&s), (b.clone(), d.clone(), false));

    // Версии нет ни в кэше, ни в сети — как без закрепления.
    let cfg = FlareSolverrGoConfig {
        chrome_version: "147".into(),
        ..FlareSolverrGoConfig::default()
    };
    let s = resolve_browser(&cfg, &dl).await;
    assert_eq!(paths(&s), (String::new(), String::new(), true));
}

/// `geckodriver` без пути браузера — Camoufox: из кэша, а не вышло — пусто
/// (служба ищет сама), и тогда идёт закреплённый Chrome, как у Go.
#[tokio::test]
async fn camoufox_fills_the_browser_of_geckodriver() {
    let dir = tempfile::tempdir().unwrap();
    let mut dl = offline(dir.path());
    (dl.chrome.platform, dl.chrome.os) = ("linux64", "linux");
    let fox = |path: &str| FlareSolverrGoConfig {
        browser_backend: " GeckoDriver ".into(),
        browser_path: path.into(),
        ..FlareSolverrGoConfig::default()
    };

    // Нигде нет и не скачать: путь пустой, служба ищет сама.
    let s = resolve_browser(&fox(""), &dl).await;
    assert_eq!(
        (s.browser_path.as_str(), s.backend.as_str()),
        ("", " GeckoDriver ")
    );

    let cached = dir.path().join("camoufox").join("camoufox");
    std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
    std::fs::write(&cached, "x").unwrap();
    let cached = cached.to_string_lossy().into_owned();
    assert_eq!(resolve_browser(&fox(""), &dl).await.browser_path, cached);
    // Путь из пробелов — не задан (обрезка, как у Go), явный — главнее.
    assert_eq!(resolve_browser(&fox("  "), &dl).await.browser_path, cached);
    let s = resolve_browser(&fox("/opt/firefox"), &dl).await;
    assert_eq!(s.browser_path, "/opt/firefox");
    // Не geckodriver — Camoufox не ищется.
    let cfg = FlareSolverrGoConfig {
        browser_backend: "chromedriver".into(),
        ..FlareSolverrGoConfig::default()
    };
    assert_eq!(resolve_browser(&cfg, &dl).await.browser_path, "");

    // Camoufox главнее закреплённого Chrome, драйвер — закреплённый.
    let (b, d) = cached_cft(dir.path(), "146.0.7103.92");
    let pinned = |path: &str| FlareSolverrGoConfig {
        chrome_version: "146.0.7103.92".into(),
        ..fox(path)
    };
    let s = resolve_browser(&pinned(""), &dl).await;
    assert_eq!(
        (s.browser_path.clone(), s.driver_path.clone()),
        (cached, d.clone())
    );
    // Camoufox не вышел — закреплённый Chrome при geckodriver, как у Go.
    std::fs::remove_dir_all(dir.path().join("camoufox")).unwrap();
    let s = resolve_browser(&pinned(""), &dl).await;
    assert_eq!((s.browser_path, s.driver_path), (b, d));
}

/// Без дисплея и Xvfb браузер запускается без окна, а с дисплеем процесса — с
/// окном. На Windows и macOS дисплей не нужен.
#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn without_a_display_the_browser_has_no_window() {
    for (display, want) in [
        (None, "headless: true"),
        (Some(""), "headless: true"),
        (Some(":7"), "headless: false"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = FlareSolverrGoConfig {
            browser_backend: "chromedriver".into(),
            headless: Some(false),
            ..FlareSolverrGoConfig::default()
        };
        let mut p = FlareProcess::with(
            &cfg,
            Some(fake_binary(dir.path())),
            dir.path().join("w"),
            offline(dir.path()),
        );
        p.display_var = display.map(Into::into);
        p.xvfb_path = None;
        let me = ask(&p).await;
        assert!(me["yaml"].as_str().unwrap().contains(want), "{display:?}");
        p.close().await;
    }
}

/// CloakBrowser весит 217 МБ: без службы, которой он нужен, он не качается.
#[tokio::test]
async fn the_browser_is_prepared_only_for_a_service() {
    let dir = tempfile::tempdir().unwrap();
    for (binary, prepared) in [(None, false), (Some(dir.path().join("flare")), true)] {
        let p = FlareProcess::with(
            &headless(),
            binary,
            dir.path().join("w"),
            offline(dir.path()),
        );
        p.prepare();
        assert_eq!(p.setup.lock().unwrap().is_some(), prepared);
        let r = p.request(get(), Duration::from_secs(5)).await;
        assert_eq!(r.status, "error");
        assert_eq!(p.setup.lock().unwrap().is_some(), prepared);
    }
}

/// Настоящий Xvfb, если он установлен: дисплей поднимается, занятые
/// пропускаются, остановка убирает замок.
#[tokio::test]
async fn xvfb_starts_on_a_free_display() {
    let Some(xvfb) = which("Xvfb") else {
        eprintln!("Xvfb не установлен — пропуск");
        return;
    };
    let (mut first, d1) = start_xvfb(Some(&xvfb)).await.expect("первый Xvfb");
    let (mut second, d2) = start_xvfb(Some(&xvfb)).await.expect("второй Xvfb");
    assert_ne!(d1, d2, "занятый дисплей не пропущен");
    for (child, d) in [(&mut first, &d1), (&mut second, &d2)] {
        let n = d.trim_start_matches(':');
        assert_eq!(
            lock_owner(Path::new(&format!("/tmp/.X{n}-lock"))),
            child.id()
        );
        child.kill().await.unwrap();
    }
}

/// Рядом с Ulov — раньше PATH, flaresolverr-go — раньше flaresolverr-rust;
/// неисполняемый файл и `flaresolverr` (может быть Python-версией) не берутся.
#[cfg(unix)]
#[test]
fn the_service_binary_is_found_by_name() {
    use std::os::unix::fs::PermissionsExt;
    let make = |p: &Path, exec: bool| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "#!/bin/sh\n").unwrap();
        let mode = if exec { 0o755 } else { 0o644 };
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let t = tempfile::tempdir().unwrap();
    let (exe, p1, p2) = (
        t.path().join("exe"),
        t.path().join("p1"),
        t.path().join("p2"),
    );
    std::fs::create_dir_all(&exe).unwrap();
    let path = std::env::join_paths([&p1, &p2]).unwrap();
    let found = || locate(Some(&exe), Some(&path));

    make(&p1.join("flaresolverr"), true);
    make(&exe.join("flaresolverr"), true);
    assert_eq!(found(), None);
    make(&p2.join("flaresolverr-rust"), true);
    assert_eq!(found(), Some(p2.join("flaresolverr-rust")));
    make(&p2.join("flaresolverr-go"), true);
    assert_eq!(found(), Some(p2.join("flaresolverr-go")));
    make(&p1.join("flaresolverr-go"), false);
    assert_eq!(found(), Some(p2.join("flaresolverr-go")));
    make(&exe.join("flaresolverr-rust"), true);
    assert_eq!(found(), Some(exe.join("flaresolverr-rust")));
    make(&exe.join("flaresolverr-go"), true);
    assert_eq!(found(), Some(exe.join("flaresolverr-go")));
    assert_eq!(locate(None, None), None);
}
