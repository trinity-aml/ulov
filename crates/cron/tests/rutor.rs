//! rutor: все четыре операции `/cron/rutor/*` против поддельного трекера и
//! сверка с настоящим Go-парсером (`tests/golden/rutor.json`,
//! `tools/cron-golden`): ответы, задачи, цикл и база.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::{Value, json};
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;
use ulov_filedb::gourl::parse_query;

#[path = "support/voices.rs"]
mod voices;

const CATEGORIES: [&str; 11] = ["1", "5", "4", "16", "12", "6", "7", "10", "17", "13", "15"];

static REAL_PAGER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="/browse/[0-9]+/[0-9]+/0/0""#).unwrap());

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rutor")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/rutor.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local rutor must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Задача прошлого запуска за пейджером: updatetasksparse её обрезает.
const PLANTED_TASKS: &str = r#"{"7":[{"updateTime":"0001-01-01T00:00:00","page":5}]}"#;

#[derive(Clone)]
struct Site {
    synthetic: Arc<String>,
    /// Запросы страниц; оборванные не считаются, как у генератора.
    pages: Arc<AtomicI64>,
}

fn synthetic(template: &str, cat: &str, page: i64) -> String {
    let code = format!("{cat:0>2}");
    template
        .replace('@', &code)
        .replace("%PAGE%", &page.to_string())
}

/// Тот же сайт, что у `rutorServer` в tools/cron-golden/rutor.go.
async fn serve_site(pages: Arc<AtomicI64>) -> String {
    async fn handle(State(site): State<Site>, uri: Uri) -> Response {
        let parts: Vec<&str> = uri.path().trim_matches('/').split('/').collect();
        if parts.len() != 5
            || parts[0] != "browse"
            || parts[3] != "0"
            || parts[4] != "0"
            || !CATEGORIES.contains(&parts[2])
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Ok(page) = parts[1].parse::<i64>() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if !(0..=1).contains(&page) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let cat = parts[2];
        if page == 1 && cat == "13" {
            // Соединение рвётся посреди ответа: у клиента — ошибка, не страница.
            let broken = futures_util::stream::once(async {
                Err::<axum::body::Bytes, _>(std::io::Error::other("abort"))
            });
            return Body::from_stream(broken).into_response();
        }
        site.pages.fetch_add(1, Ordering::SeqCst);
        let rows = synthetic(&site.synthetic, cat, page);
        let body = if page == 0 {
            let snapshot = fixture(&format!("browse_0_{cat}.html"));
            let snapshot = REAL_PAGER.replace_all(&snapshot, r##"href="#""##);
            format!(r#"{snapshot}{rows}<a href="/browse/1/{cat}/0/0">page 1</a>"#)
        } else if cat == "15" {
            "<html></html>".into()
        } else {
            format!("<html>{rows}</html>")
        };
        Html(body).into_response()
    }

    let site = Site {
        synthetic: Arc::new(fixture("synthetic_rows.html")),
        pages,
    };
    let app = axum::Router::new().fallback(handle).with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.rutor.host = host.into();
    cfg.trackers.rutor.alias = String::new();
    cfg.trackers.rutor.parse_delay = 0;
    cfg
}

fn setup(cfg: ulov_config::Config, db: Arc<Db>, data: &Path) -> Arc<Cron> {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db, fetcher, data);
    cron.ctx().set_local_zone(golden_zone());
    cron
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    (dir, path)
}

async fn run(cron: &Cron, op: &str, query: &str) -> ulov_cron::Reply {
    cron.run("rutor", op, &parse_query(query)).await.unwrap()
}

fn dump(db: &Arc<Db>, host: &str) -> serde_json::Map<String, Value> {
    db.save_changes_to_file_now().unwrap();
    let mut out = serde_json::Map::new();
    for key in db.master_entries().into_keys() {
        let bucket = db.open_read_no_cache(&key).unwrap();
        let raw = serde_json::to_string(&bucket)
            .unwrap()
            .replace(host, "http://HOST");
        let mut rows: serde_json::Map<String, Value> = serde_json::from_str(&raw).unwrap();
        for row in rows.values_mut() {
            if row["updateTime"].as_str().is_some_and(|v| !v.is_empty()) {
                row["updateTime"] = json!("<now>");
            }
            for field in ["voices", "languages"] {
                if let Some(values) = row.get_mut(field).and_then(Value::as_array_mut) {
                    values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                }
            }
        }
        out.insert(key, Value::Object(rows));
    }
    out
}

fn without_text(body: &Value) -> Value {
    let mut body = body.clone();
    body.as_object_mut().unwrap().remove("text");
    body
}

/// Файл задач в виде эталона: «сегодня» и номер цикла замаскированы.
fn tasks_after(data: &Path) -> Value {
    let mut tasks: Value =
        serde_json::from_slice(&std::fs::read(data.join("temp/rutor_taskParse.json")).unwrap())
            .unwrap();
    for list in tasks.as_object_mut().unwrap().values_mut() {
        for t in list.as_array_mut().unwrap() {
            if t["updateTime"] != "0001-01-01T00:00:00" {
                t["updateTime"] = json!("<today>");
            }
            if t.get("parseAllCycleId").is_some() {
                t["parseAllCycleId"] = json!("<cycle>");
            }
        }
    }
    tasks
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("rutor", &mut want);
    let pages = Arc::new(AtomicI64::new(0));
    let host = serve_site(pages.clone()).await;
    let count = |op: &str| {
        assert_eq!(
            pages.swap(0, Ordering::SeqCst),
            want["pages"][op].as_i64().unwrap(),
            "page requests of {op}"
        );
    };
    let (_dir, data) = tmp();
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::write(data.join("temp/rutor_taskParse.json"), PLANTED_TASKS).unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg, db.clone(), &data);

    assert!(cron.has_route("rutor", "parse"));
    for run_name in ["first", "second"] {
        let reply = run(&cron, "parse", "").await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(without_text(&reply.body), want[run_name], "{run_name}");
        let expected = &want[run_name];
        assert_eq!(
            reply.body["text"],
            format!(
                "fetched={} +{} ~{} ={} failed={}",
                expected["fetched"],
                expected["added"],
                expected["updated"],
                expected["skipped"],
                expected["failed"]
            )
        );
    }

    count("parse");

    let reply = run(&cron, "updatetasksparse", "").await;
    assert_eq!(reply.raw.as_deref(), want["updatetasksparse"].as_str());
    count("updatetasksparse");
    let reply = run(&cron, "parselatest", "pages=2").await;
    assert_eq!(reply.body, json!({"status": want["parselatest"]}));
    count("parselatest");
    let reply = run(&cron, "parsealltask", "").await;
    assert_eq!(reply.body, json!({"status": want["parsealltask"]}));
    count("parsealltask");
    let reply = run(&cron, "parsealltask", "force=true").await;
    assert_eq!(reply.body, json!({"status": want["forced"]}));
    count("forced");
    assert_eq!(tasks_after(&data), want["tasks"]);

    let cycle: Value =
        serde_json::from_slice(&std::fs::read(data.join("temp/rutor_parseAllCycle.json")).unwrap())
            .unwrap();
    let tasks: Value =
        serde_json::from_slice(&std::fs::read(data.join("temp/rutor_taskParse.json")).unwrap())
            .unwrap();
    // Номер цикла — тот, что в файле цикла (в эталоне он замаскирован).
    for (cat, list) in tasks.as_object().unwrap() {
        for task in list.as_array().unwrap() {
            if let Some(id) = task.get("parseAllCycleId") {
                assert_eq!(id, &cycle["cycleId"], "{cat} {task}");
            }
        }
    }

    let got = dump(&db, &host);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(got.len(), expected.len());
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn config_missing_does_not_crawl() {
    let (_dir, data) = tmp();
    let cfg = config("");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg, db, &data);
    let reply = run(&cron, "parse", "").await;
    assert_eq!(
        reply.body,
        json!({
            "status": "config missing", "fetched": 0, "added": 0, "updated": 0,
            "skipped": 0, "failed": 0, "by_category": null,
            "text": "fetched=0 +0 ~0 =0 failed=0"
        })
    );
}

#[test]
fn golden_dates_are_fixed_not_dynamic() {
    // Даты rutor всегда приходят из страницы; в dump они не маскируются.
    let value = golden();
    let buckets = value["buckets"].as_object().unwrap();
    assert!(buckets.values().any(|bucket| {
        bucket.as_object().is_some_and(|rows| {
            rows.values()
                .any(|row| row["createTime"].as_str().is_some_and(|v| v.ends_with('Z')))
        })
    }));
}
