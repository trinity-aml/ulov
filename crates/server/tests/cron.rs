//! Маршруты `/cron/*`: выбор обработчика, ответ, итог в `tracker_runs.json`
//! и главное — обход, который не прерывается, когда клиент отключился.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method};
use serde_json::{Value, json};
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;
use ulov_filedb::tracks::TracksDb;
use ulov_server::{Request, Server, VersionInfo};

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        Box::pin(async { V1Response::error("no browser in tests") })
    }
    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Сайт anibelka из одной темы в разделе 33. Вход для mazepa: `bb_` кука на
/// любой пароль; его разделы — пустые страницы.
async fn serve_site(downloads: Arc<AtomicUsize>) -> String {
    use axum::routing::{get, post};
    type Q = Query<HashMap<String, String>>;
    async fn forum(Query(q): Q) -> axum::response::Html<&'static str> {
        axum::response::Html(if q.get("f").map(String::as_str) == Some("33") {
            r#"<a href="./viewtopic.php?t=5&amp;sid=1" class="topictitle">[rus] Тест &amp; проверка / Test [TV][2024, комедия]</a>"#
        } else {
            "<html></html>"
        })
    }
    async fn topic() -> axum::response::Html<&'static str> {
        axum::response::Html(
            r#"<a href="./download/file.php?id=77&amp;x=1" class="postlink" tooltip="Скачать торрент">t</a>
            Размер: <b>1.5&nbsp;ГБ</b> Добавлен: <b><span title="">01 дек 2026, 10:00</span></b>
            Сидеров: <span class="seed"><b>4</b></span> Личеров: <span class="leech"><b>2</b></span>"#,
        )
    }
    async fn download(State(n): State<Arc<AtomicUsize>>) -> &'static [u8] {
        n.fetch_add(1, Ordering::SeqCst);
        b"d4:infod6:lengthi1e4:name1:xee"
    }
    async fn login() -> ([(&'static str, &'static str); 1], &'static str) {
        ([("set-cookie", "bb_session=s; path=/")], "")
    }
    let app = axum::Router::new()
        .route("/login.php", post(login))
        .route("/viewforum.php", get(forum))
        .route("/viewtopic.php", get(topic))
        .route("/download/file.php", get(download))
        .with_state(downloads);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn server(data: &Path, host: &str, delay_ms: i64) -> Arc<Server> {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.anibelka.host = host.into();
    cfg.trackers.anibelka.parse_delay = delay_ms;
    cfg.trackers.mazepa.host = host.into();
    cfg.trackers.mazepa.parse_delay = 0;
    cfg.trackers.bitru.host = host.into();
    let db = Arc::new(Db::new(cfg.clone(), data));
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let version = VersionInfo {
        version: "t".into(),
        git_sha: "t".into(),
        git_branch: "t".into(),
        build_date: "t".into(),
    };
    let s = Server::new(
        cfg.clone(),
        db.clone(),
        Arc::new(TracksDb::new(data)),
        version,
    );
    s.set_cron(Cron::new(cfg, db, fetcher, data));
    s
}

fn req(method: Method, target: &str) -> Request {
    let local: IpAddr = "127.0.0.1".parse().unwrap();
    Request::from_target(
        method,
        &format!("http://127.0.0.1{target}"),
        HeaderMap::new(),
        Some(local),
    )
    .unwrap()
}

fn body(r: &ulov_server::Response) -> Value {
    serde_json::from_slice(&r.body).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn routes_reply_and_record() {
    let downloads = Arc::new(AtomicUsize::new(0));
    let host = serve_site(downloads.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &host, 0);

    for target in [
        "/cron/anibelka/nope",
        // Не перенесённый трекер — тоже 404. Имя заведомо не трекер: с
        // настоящим именем тест после его переноса пошёл бы на настоящий сайт.
        "/cron/nosuchtracker/parse",
        "/cron/anibelka/parse/",
        "/cron/anibelka",
    ] {
        assert_eq!(
            s.handle(req(Method::GET, target)).await.status,
            404,
            "{target}"
        );
    }
    let r = s.handle(req(Method::POST, "/cron/anibelka/parse")).await;
    assert_eq!((r.status, r.body.len()), (405, 0));

    // Путь в верхнем регистре — тот же маршрут (прослойка приводит его к нижнему).
    let r = s
        .handle(req(Method::GET, "/cron/AniBelka/Parse?page=0"))
        .await;
    assert_eq!(r.status, 200);
    assert!(r.body.ends_with(b"}\n"));
    assert_eq!(
        body(&r),
        json!({"status": "ok", "fetched": 1, "added": 1, "updated": 0, "skipped": 0, "failed": 0,
            "text": "fetched=1 +1 ~0 =0 failed=0"})
    );
    let runs = s.runs.for_tracker("anibelka");
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (runs[0].op.as_str(), runs[0].http, runs[0].added),
        ("parse", 200, 1)
    );

    let r = s
        .handle(req(Method::GET, "/cron/anibelka/updatetasksparse"))
        .await;
    assert_eq!(body(&r), json!({"status": "ok", "sections": 5, "pages": 5}));
    let file: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("temp/tracker_runs.json")).unwrap())
            .unwrap();
    let ops: Vec<&str> = file
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["op"].as_str().unwrap())
        .collect();
    assert_eq!(ops, ["parse", "updatetasksparse"]);

    // Без подключённых парсеров маршрутов нет.
    let bare = Server::new(
        ulov_config::Config::defaults(),
        Arc::new(Db::new(ulov_config::Config::defaults(), dir.path())),
        Arc::new(TracksDb::new(dir.path())),
        VersionInfo {
            version: String::new(),
            git_sha: String::new(),
            git_branch: String::new(),
            build_date: String::new(),
        },
    );
    assert_eq!(
        bare.handle(req(Method::GET, "/cron/anibelka/parse"))
            .await
            .status,
        404
    );
}

/// `/cron/bitruapi/*` — прежний адрес парсера bitru: идущий обход и его итог
/// числятся за bitru.
#[tokio::test(flavor = "multi_thread")]
async fn the_old_bitru_address_counts_as_bitru() {
    let (open, gate) = tokio::sync::watch::channel(false);
    let app = axum::Router::new().fallback(move || {
        let mut gate = gate.clone();
        async move {
            let _ = gate.wait_for(|o| *o).await;
            axum::http::StatusCode::NOT_FOUND
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &host, 0);
    let crawl = tokio::spawn({
        let s = s.clone();
        async move { s.handle(req(Method::GET, "/cron/bitruapi/parse")).await }
    });
    // Реестр обходов общий на процесс: рядом могут идти обходы других тестов.
    let running = || async {
        let r = s.handle(req(Method::GET, "/health/background-jobs")).await;
        String::from_utf8(r.body).unwrap()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !running().await.contains(r#""bitru""#) {
        assert!(
            std::time::Instant::now() < deadline,
            "обхода bitru не видно"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!running().await.contains("bitruapi"));
    open.send(true).unwrap();
    assert_eq!(crawl.await.unwrap().status, 500);
    let runs = s.runs.for_tracker("bitru");
    assert_eq!(runs.len(), 1);
    assert_eq!((runs[0].op.as_str(), runs[0].http), ("parse", 500));
    assert!(s.runs.for_tracker("bitruapi").is_empty());
}

/// cron дёргает маршрут через curl, и curl может отключиться. Обработчик при
/// этом уничтожается, а обход должен дойти до конца и записать итог.
#[tokio::test(flavor = "multi_thread")]
async fn crawl_survives_client_disconnect() {
    let downloads = Arc::new(AtomicUsize::new(0));
    let host = serve_site(downloads.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    // Пауза между запросами — обход идёт около 2 с.
    let s = server(dir.path(), &host, 250);

    let handler = s.handle(req(Method::GET, "/cron/anibelka/parse"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), handler)
            .await
            .is_err(),
        "the crawl should still be running"
    );
    // Обработчик уничтожен; ждём итог обхода.
    let mut recorded = Vec::new();
    for _ in 0..100 {
        recorded = s.runs.for_tracker("anibelka");
        if !recorded.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        recorded.len(),
        1,
        "the crawl was cancelled with its handler"
    );
    assert_eq!((recorded[0].status.as_str(), recorded[0].added), ("ok", 1));
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
}

/// Отказ авторизации по HTTP: 500, `status: work_login`, причина в `error`, и
/// так же — в итоге запуска.
#[tokio::test(flavor = "multi_thread")]
async fn work_login_over_http() {
    let host = serve_site(Arc::new(AtomicUsize::new(0))).await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &host, 0);
    let r = s.handle(req(Method::GET, "/cron/mazepa/parse")).await;
    assert_eq!(r.status, 500);
    assert_eq!(
        String::from_utf8(r.body).unwrap(),
        "{\"error\":\"mazepa: login is not configured: not authorized\",\"status\":\"work_login\"}\n"
    );
    let runs = s.runs.for_tracker("mazepa");
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (
            runs[0].http,
            runs[0].status.as_str(),
            runs[0].error.as_str()
        ),
        (
            500,
            "work_login",
            "mazepa: login is not configured: not authorized"
        )
    );
}

/// `updatetasksparse` у mazepa отдаёт задачи, а в них поля структуры Go идут
/// в своём порядке (`updateTime`, потом `page`), не по алфавиту.
#[tokio::test(flavor = "multi_thread")]
async fn tasks_body_keeps_go_field_order() {
    let host = serve_site(Arc::new(AtomicUsize::new(0))).await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &host, 0);
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.anibelka.host = host.clone();
    cfg.trackers.mazepa.host = host.clone();
    cfg.trackers.mazepa.login.u = "u".into();
    s.update_config(cfg);
    let r = s
        .handle(req(Method::GET, "/cron/mazepa/updatetasksparse"))
        .await;
    assert_eq!(r.status, 200);
    let text = String::from_utf8(r.body).unwrap();
    assert!(
        text.starts_with(
            r#"{"status":"ok","tasks":{"10":[{"updateTime":"0001-01-01T00:00:00","page":0}],"11":["#
        ),
        "{text}"
    );
    assert!(text.ends_with("}\n"));
    assert_eq!(body_of(&text)["tasks"].as_object().unwrap().len(), 27);
}

fn body_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}
