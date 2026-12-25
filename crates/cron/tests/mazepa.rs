//! mazepa: все четыре операции `/cron/mazepa/*` против поддельного трекера со
//! входом и сверка с настоящим парсером jacred-go (`tests/golden/mazepa.json`,
//! `tools/cron-golden`): ответы, тело `updatetasksparse`, форма входа и база.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde_json::{Value, json};
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, GoTime, gotime};

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mazepa")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

fn golden() -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/mazepa.json");
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local mazepa must not need the browser");
    }
    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Default)]
struct Site {
    logins: usize,
    login_body: String,
}

type Shared = Arc<Mutex<Site>>;

fn torrent(id: &str) -> Vec<u8> {
    let ann = "http://t/ann?uk=SECRET";
    let name = format!("mazepa-{id}.mkv");
    format!(
        "d8:announce{}:{ann}4:infod6:lengthi1e4:name{}:{name}ee",
        ann.len(),
        name.len()
    )
    .into_bytes()
}

fn authed(h: &HeaderMap) -> bool {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .any(|c| c.trim() == "bb_session=stub-session")
}

/// Тот же сайт, что у `mazepaSite` в tools/cron-golden/mazepa.go.
async fn serve_site(site: Shared) -> String {
    use axum::routing::{get, post};
    type Q = Query<HashMap<String, String>>;
    async fn login(State(s): State<Shared>, body: String) -> Response {
        let mut st = s.lock().unwrap();
        st.logins += 1;
        st.login_body = body.clone();
        let form = parse_query(&body);
        if form.get("login_username") == "stub-user" && form.get("login_password") == "stub pass&="
        {
            let mut h = HeaderMap::new();
            h.append(
                header::SET_COOKIE,
                "bb_session=stub-session; Path=/".parse().unwrap(),
            );
            h.append(
                header::SET_COOKIE,
                "bb_data=stub-data; Path=/".parse().unwrap(),
            );
            h.insert(header::LOCATION, "/index.php".parse().unwrap());
            return (StatusCode::FOUND, h).into_response();
        }
        StatusCode::OK.into_response()
    }
    async fn forum(h: HeaderMap, Query(q): Q) -> Html<String> {
        Html(if !authed(&h) {
            fixture("forum_f12_guest.html")
        } else if q.get("f").map(String::as_str) == Some("12")
            && q.get("start").map(String::as_str) == Some("0")
        {
            fixture("forum_f12.html") + &fixture("synthetic_rows.html")
        } else {
            "<html>пусто</html>".into()
        })
    }
    async fn dl(h: HeaderMap, Query(q): Q) -> Response {
        let id = q.get("id").cloned().unwrap_or_default();
        if !authed(&h) {
            Html(r#"<html><a href="login.php">Вхід</a></html>"#).into_response()
        } else if id == "666" {
            Html("<html>Файл відсутній</html>").into_response()
        } else {
            torrent(&id).into_response()
        }
    }
    let app = axum::Router::new()
        .route("/login.php", post(login))
        .route("/viewforum.php", get(forum))
        .route("/dl.php", get(dl))
        .with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn setup(host: &str, password: &str, data: &Path) -> (Arc<Cron>, Arc<Db>) {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.mazepa.host = host.into();
    cfg.trackers.mazepa.login.u = "stub-user".into();
    cfg.trackers.mazepa.login.p = password.into();
    cfg.trackers.mazepa.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), data));
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db.clone(), fetcher, data);
    // 300 мс после каждого .torrent и 800 мс между страницами — зашиты в
    // парсере; на результат не влияют.
    cron.ctx().skip_fixed_pauses();
    (cron, db)
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    (dir, data)
}

async fn run(cron: &Cron, op: &str, query: &str) -> ulov_cron::Reply {
    cron.run("mazepa", op, &parse_query(query)).await.unwrap()
}

/// Бакеты базы в виде эталона: адрес сервера — http://HOST, «сейчас» замаскировано.
fn dump(db: &Arc<Db>, host: &str, start: GoTime) -> serde_json::Map<String, Value> {
    db.save_changes_to_file_now().unwrap();
    let mut out = serde_json::Map::new();
    for key in db.master_entries().into_keys() {
        let b = db.open_read_no_cache(&key).unwrap();
        let raw = serde_json::to_string(&b)
            .unwrap()
            .replace(host, "http://HOST");
        let mut rows: serde_json::Map<String, Value> = serde_json::from_str(&raw).unwrap();
        for row in rows.values_mut() {
            if row["updateTime"].as_str().is_some_and(|u| !u.is_empty()) {
                row["updateTime"] = json!("<now>");
            }
            let created = row["createTime"]
                .as_str()
                .and_then(gotime::parse_rfc3339_strict);
            if created.is_some_and(|t| t >= start) {
                row["createTime"] = json!("<now>");
            }
        }
        out.insert(key, Value::Object(rows));
    }
    out
}

fn without_text(body: &Value) -> Value {
    let mut b = body.clone();
    b.as_object_mut().unwrap().remove("text");
    b
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let want = golden();
    let site = Shared::default();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let (cron, db) = setup(&host, "stub pass&=", &data);
    let start = GoTime::now();

    for run_name in ["first", "second"] {
        let r = run(&cron, "parse", "").await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(without_text(&r.body), want[run_name], "{run_name}");
        if run_name == "first" {
            // Личный passkey из адреса трекера в .torrent не попадает в magnet.
            // Смотреть надо после первого обхода: второй сокращает magnet из
            // базы до infohash, и след пропадает.
            let magnets: Vec<String> = dump(&db, &host, start)
                .values()
                .flat_map(|b| b.as_object().unwrap().values())
                .filter_map(|r| r["magnet"].as_str().map(String::from))
                .collect();
            assert_eq!(magnets.len(), 56);
            let from_files = magnets.iter().filter(|m| m.contains("&dn=mazepa-")).count();
            assert_eq!(
                from_files, 55,
                "every row but the inline magnet came from its .torrent"
            );
            for m in &magnets {
                assert!(!m.contains("tr=") && !m.contains("SECRET"), "{m}");
            }
        }
    }
    let r = run(&cron, "updatetasksparse", "").await;
    assert_eq!(r.raw.as_deref(), want["updatetasksparse"].as_str());
    let r = run(&cron, "parselatest", "pages=1").await;
    assert_eq!(r.body, json!({"status": want["parselatest"]}));
    let r = run(&cron, "parsealltask", "").await;
    assert_eq!(r.body, json!({"status": want["parsealltask"]}));
    {
        let st = site.lock().unwrap();
        assert_eq!(
            st.logins as u64,
            want["logins"].as_u64().unwrap(),
            "one login for the whole run"
        );
        assert_eq!(st.login_body, want["loginBody"].as_str().unwrap());
    }

    let got = dump(&db, &host, start);
    let want_buckets = want["buckets"].as_object().unwrap();
    assert_eq!(got.len(), want_buckets.len());
    for (key, rows) in want_buckets {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }

    // Кука сессии сохраняется для следующего запуска, и он не входит заново.
    // Запись на диск отложена, как в Go; остановка её дописывает.
    cron.ctx().fetcher.sessions().flush();
    let (again, _) = setup(&host, "stub pass&=", &data);
    let r = run(&again, "parselatest", "pages=1").await;
    assert_eq!(r.body, json!({"status": "12 - 0\n"}));
    assert_eq!(site.lock().unwrap().logins, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_login_is_work_login() {
    let want = golden();
    let site = Shared::default();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let (cron, _) = setup(&host, "wrong", &data);

    let r = run(&cron, "parse", "").await;
    assert_eq!(r.status, 500);
    assert_eq!(r.body, want["refused"]);

    // Повтор в течение паузы после отказа: вход не повторяется, но это
    // по-прежнему отказ авторизации, а не «всё хорошо».
    for op in ["parsealltask", "parselatest", "updatetasksparse"] {
        let r = run(&cron, op, "").await;
        assert_eq!(r.status, 500, "{op}");
        assert_eq!(r.body["status"], "work_login", "{op}");
        let err = r.body["error"].as_str().unwrap();
        assert!(
            err.starts_with("mazepa: login retry held off for ")
                && err.ends_with(": not authorized"),
            "{op}: {err}"
        );
    }
    assert_eq!(site.lock().unwrap().logins, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_login_configured() {
    let site = Shared::default();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let (cron, _) = setup(&host, "", &data);
    let mut cfg = cron.ctx().config().as_ref().clone();
    cfg.trackers.mazepa.login.u = String::new();
    cron.update_config(cfg);
    let r = run(&cron, "parse", "").await;
    assert_eq!(
        r.body,
        json!({"error": "mazepa: login is not configured: not authorized", "status": "work_login"})
    );
    assert_eq!(site.lock().unwrap().logins, 0);

    let mut cfg = cron.ctx().config().as_ref().clone();
    cfg.trackers.mazepa.host = String::new();
    cron.update_config(cfg);
    let r = run(&cron, "parse", "").await;
    assert_eq!(r.body["status"], "config missing");
}
