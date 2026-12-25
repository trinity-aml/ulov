//! То, чего не видит эталон `golden.rs` для `/admin/*`: осознанное отличие от
//! Go (резервная копия без учётных данных не стирает их в живом конфиге),
//! архив, восстановленный на чистый сервер, и права записанных файлов.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, Method};
use serde_json::Value;
use ulov_filedb::Db;
use ulov_filedb::tracks::TracksDb;
use ulov_server::{Request, Response, Server, VersionInfo};

const CONFIG: &str = "apikey: k\nglobalproxy:\n  - pattern: x\n    username: puser\n    password: ppass\n    list:\n      - socks5://127.0.0.1:9050\nRutor:\n  cookie: \"sid=live\"\n";

fn server(work: &Path, yaml: &str) -> Arc<Server> {
    let data = work.join("Data");
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::create_dir_all(data.join("cookie")).unwrap();
    let (cfg, warnings) = ulov_config::parse(yaml);
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let tracks = Arc::new(TracksDb::new(&data));
    let version = VersionInfo {
        version: "dev".into(),
        git_sha: "unknown".into(),
        git_branch: "unknown".into(),
        build_date: String::new(),
    };
    let s = Server::new(cfg, db, tracks, version);
    s.set_work_dir(work);
    s
}

async fn call(s: &Arc<Server>, method: Method, url: &str, body: Vec<u8>) -> Response {
    let mut h = HeaderMap::new();
    h.insert("X-Api-Key", HeaderValue::from_static("k"));
    let req = Request::from_target(method, url, h, Some("127.0.0.1".parse().unwrap()))
        .unwrap()
        .with_body(body);
    s.handle(req).await
}

async fn config(s: &Arc<Server>) -> Value {
    let r = call(s, Method::GET, "/admin/config", Vec::new()).await;
    assert_eq!(r.status, 200);
    serde_json::from_slice(&r.body).unwrap()
}

/// Go-шный `stripConfigCredentials` работает с поверхностной копией конфига:
/// срез `globalproxy` у неё общий с живым, и резервная копия без учётных
/// данных стирает логин и пароль прокси в работающем процессе. Здесь — нет.
#[tokio::test]
async fn a_backup_without_credentials_keeps_the_live_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), CONFIG);
    let r = call(&s, Method::GET, "/admin/backup", Vec::new()).await;
    assert_eq!(r.status, 200);
    let cfg = config(&s).await;
    assert_eq!(cfg["globalproxy"][0]["username"], "puser");
    assert_eq!(cfg["globalproxy"][0]["password"], "ppass");
    assert_eq!(cfg["Rutor"]["cookie"], "sid=live");
}

/// Архив с учётными данными, восстановленный на чистый сервер, даёт тот же
/// конфиг, расписание и файлы состояния; записанное — с правами 0600, а
/// прежние файлы остаются рядом как `.before-restore`.
#[tokio::test]
async fn an_archive_restores_onto_a_clean_server() {
    let src = tempfile::tempdir().unwrap();
    let s = server(src.path(), CONFIG);
    std::fs::write(
        src.path().join("crontab"),
        "*/5 * * * * curl -s \"http://x/a\"\n",
    )
    .unwrap();
    let temp = src.path().join("Data/temp");
    std::fs::write(temp.join("rutor_taskParse.json"), "{\"1\":[]}").unwrap();
    std::fs::write(temp.join("stats.json"), "[]").unwrap();
    std::fs::write(
        src.path().join("Data/cookie/rutor.info.json"),
        "{\"cookie\":\"c=1\"}",
    )
    .unwrap();
    let archive = call(&s, Method::GET, "/admin/backup?credentials=1", Vec::new()).await;
    assert_eq!(archive.status, 200);

    let dst = tempfile::tempdir().unwrap();
    std::fs::write(dst.path().join("crontab"), "# old\n").unwrap();
    let d = server(dst.path(), "apikey: k\n");
    let r = call(
        &d,
        Method::POST,
        "/admin/backup/restore",
        archive.body.clone(),
    )
    .await;
    let report: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(r.status, 200, "{report}");
    assert_eq!(report["credentials"], "restored from the archive");
    assert_eq!(
        report["restored"],
        serde_json::json!([
            "cookie/rutor.info.json",
            "crontab",
            "init.yaml",
            "temp/rutor_taskParse.json"
        ])
    );
    // `headless` пишется в init.yaml явно (как у Go), и после записи и
    // чтения «по умолчанию» становится `true`.
    let (mut got, mut want) = (config(&d).await, config(&s).await);
    got["flaresolverr_go"].take();
    want["flaresolverr_go"].take();
    assert_eq!(got, want);
    let read = |p: &Path| std::fs::read_to_string(p).unwrap();
    assert_eq!(
        read(&dst.path().join("crontab")),
        read(&src.path().join("crontab"))
    );
    assert_eq!(read(&dst.path().join("crontab.before-restore")), "# old\n");
    assert!(!dst.path().join("Data/temp/stats.json").exists());
    for f in [
        "init.yaml",
        "crontab",
        "Data/temp/rutor_taskParse.json",
        "Data/cookie/rutor.info.json",
    ] {
        let mode = std::fs::metadata(dst.path().join(f))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{f}");
    }
    // Временных файлов не осталось.
    let leftovers: Vec<_> = std::fs::read_dir(dst.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Расписание, записанное из `/admin/scheduler`, снова читается тем же
/// разбором: текстовые строки и выравнивание остаются как были.
#[tokio::test]
async fn a_saved_schedule_reads_back() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "apikey: k\nschedulerfile: sub/dir/jobs\n");
    let body = br##"{"entries":[{"kind":"text","text":"# note"},{"kind":"job","spec":"*/5  * * * *","url":"/cron/rutor/parse","flags":"-s ","disabled":true}]}"##;
    let r = call(&s, Method::POST, "/admin/scheduler", body.to_vec()).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("sub/dir/jobs")).unwrap(),
        "# note\n# */5  * * * *    curl -s \"/cron/rutor/parse\"\n"
    );
    let r = call(&s, Method::GET, "/admin/scheduler", Vec::new()).await;
    let v: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["path"], "sub/dir/jobs");
    assert_eq!(v["entries"][1]["disabled"], true);
    assert_eq!(v["entries"][1]["spec"], "*/5  * * * *");
}

/// `io.LimitReader`: тело `/admin/config` читается до 2 МиБ, `/admin/scheduler`
/// — до 1 МиБ, и JSON длиннее обрывается (`invalid JSON`); ровно по пределу —
/// годен.
#[tokio::test]
async fn bodies_are_cut_at_the_go_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "apikey: k\n");
    let config_body = |n: usize| {
        let pad = n - r#"{"trackscategory":""}"#.len();
        format!(r#"{{"trackscategory":"{}"}}"#, "a".repeat(pad)).into_bytes()
    };
    let r = call(
        &s,
        Method::POST,
        "/admin/config",
        config_body((2 << 20) + 1),
    )
    .await;
    assert_eq!(r.status, 400);
    assert!(String::from_utf8_lossy(&r.body).contains("invalid JSON: "));
    let r = call(&s, Method::POST, "/admin/config", config_body(2 << 20)).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));

    let schedule_body = |n: usize| {
        let pad = n - r##"{"entries":[{"kind":"text","text":"#"}]}"##.len();
        format!(
            r##"{{"entries":[{{"kind":"text","text":"#{}"}}]}}"##,
            "a".repeat(pad)
        )
        .into_bytes()
    };
    let r = call(
        &s,
        Method::POST,
        "/admin/scheduler",
        schedule_body((1 << 20) + 1),
    )
    .await;
    assert_eq!(r.status, 400);
    assert!(String::from_utf8_lossy(&r.body).contains("invalid JSON: "));
    let r = call(&s, Method::POST, "/admin/scheduler", schedule_body(1 << 20)).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
}

/// С ключами страницы и их файлы открываются без них (ключ они спросят сами), а
/// данные — нет, каким бы путём их ни просили.
#[tokio::test]
async fn pages_open_without_keys_but_data_does_not() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "apikey: k\ndevkey: d\n");
    let get = async |url: &str| {
        let from = Some("192.168.1.9".parse().unwrap());
        let req = Request::from_target(Method::GET, url, HeaderMap::new(), from).unwrap();
        let r = s.handle(req).await;
        (r.status, r.body)
    };
    for url in [
        "/",
        "/stats",
        "/settings",
        "/trackers",
        "/trackers/",
        "/schedule",
        "/schedule/",
        "/assets/app.js",
        "/assets/app.css",
        "/img/icon-32.png",
        "/manifest.json",
        "/opensearch.xml",
    ] {
        assert_eq!(get(url).await.0, 200, "{url}");
    }
    for url in [
        "/admin/config",
        "/admin/scheduler",
        "/stats/parsers",
        "/cron/rutor/parse",
        "/api/v1.0/torrents?search=x",
        "/trackers.txt",
        "/trackers/x",
    ] {
        assert_eq!(get(url).await.0, 401, "{url}");
    }
    let search = get("/").await.1;
    for url in [
        "/assets/../admin/config",
        "/img/%2e%2e/admin/config",
        "/assets/..%2fadmin/config",
        "/assets//../../admin/config",
        "/trackers/../admin/config",
    ] {
        let (status, body) = get(url).await;
        // Закодированные точки уходят в корень: незнакомый путь — страница поиска.
        assert!(
            [307, 401].contains(&status) || (status, &body) == (200, &search),
            "{url}: {status}"
        );
    }
}
