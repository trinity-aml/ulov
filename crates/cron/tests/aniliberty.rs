//! aniliberty: `/cron/aniliberty/parse` против поддельного
//! `/api/v1/anime/torrents` и сверка с настоящим Go-парсером
//! (`tests/golden/aniliberty.json`, `tools/cron-golden/aniliberty.go`):
//! ответы, запросы по прогонам, журнал, база и время бакетов в индексе.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, name_to_hash};

#[path = "support/voices.rs"]
mod voices;

/// Ответы, текст ошибки которых — от HTTP-клиента Go.
const FOREIGN_ERRORS: [&str; 1] = ["refused"];

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/aniliberty")
        .join(name);
    let text = std::fs::read_to_string(path).unwrap();
    let mut out = Vec::new();
    let mut parts = text.split("%BADUTF8%");
    out.extend_from_slice(parts.next().unwrap().as_bytes());
    for p in parts {
        out.extend_from_slice(b"\xF0\x9F\x98");
        out.extend_from_slice(p.as_bytes());
    }
    out
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/aniliberty.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("aniliberty must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `anilibertySite` генератора.
#[derive(Default)]
struct Site {
    phase: &'static str,
    requests: Vec<Value>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
}

type Shared = Arc<Mutex<Site>>;

fn header_str(h: &HeaderMap, name: header::HeaderName) -> String {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn handle(State(site): State<Shared>, uri: Uri, headers: HeaderMap) -> Response {
    let (phase, held) = {
        let mut s = site.lock().unwrap();
        s.requests.push(json!({
            "uri": uri.path_and_query().unwrap().as_str(),
            "accept": header_str(&headers, header::ACCEPT),
            "cookie": header_str(&headers, header::COOKIE),
        }));
        (s.phase, s.held.clone())
    };
    if uri.path() != "/api/v1/anime/torrents" {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    }
    let page = parse_query(uri.query().unwrap_or("")).get("page");
    let send =
        |name: &str| ([(header::CONTENT_TYPE, "application/json")], fixture(name)).into_response();
    let busy = || (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
    match (phase, page.as_str()) {
        ("normal", "1" | "2" | "3") => send(&format!("p{page}.json")),
        ("normal", _) => send("emptydata.json"),
        ("gap", "1") => send("gap1.json"),
        ("gap", "3") => send("gap3.json"),
        ("gap", _) => send("emptydata.json"),
        ("fail2", "1") => send("fail2_1.json"),
        ("fail2", _) => busy(),
        ("hold", _) => {
            let (held, release) = held.unwrap();
            held.notify_one();
            release.notified().await;
            send("emptydata.json")
        }
        ("status503", _) => busy(),
        ("status404", _) => (StatusCode::NOT_FOUND, "404 page not found\n").into_response(),
        ("empty", _) => ([(header::CONTENT_TYPE, "application/json")], "").into_response(),
        (phase, _) => send(&format!("{phase}.json")),
    }
}

async fn serve_site(site: Shared) -> String {
    let app = axum::Router::new().fallback(handle).with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.aniliberty;
    ts.host = host.into();
    ts.alias = String::new();
    ts.parse_delay = 0;
    ts.log = true;
    cfg.log_parsers = true;
    cfg
}

fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> Arc<Cron> {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    Cron::new(cfg, db.clone(), fetcher, data)
}

/// Ответ маршрута, как `anilibertyReply` генератора: код и тело.
async fn reply(cron: &Cron, query: &str) -> Value {
    let r = cron
        .run("aniliberty", "parse", &parse_query(query))
        .await
        .unwrap();
    let mut body = r.body;
    body["code"] = json!(r.status);
    body
}

/// Время не раньше начала прогона — «<now>».
fn mask_time(v: &str, start: GoTime) -> Value {
    match gotime::parse_rfc3339_strict(v) {
        Some(t) if t >= start => json!("<now>"),
        _ => json!(v),
    }
}

/// Бакеты и индекс, как `anilibertyDump` генератора.
fn dump(db: &Arc<Db>, host: &str, start: GoTime) -> (Value, Value) {
    db.save_changes_to_file_now().unwrap();
    let mut buckets = serde_json::Map::new();
    let mut index = serde_json::Map::new();
    for (key, info) in db.master_entries() {
        let when = gotime::format_rfc3339_nano(info.update_time);
        index.insert(key.clone(), mask_time(&when, start));
        let b = db.open_read_no_cache(&key).unwrap();
        let raw = serde_json::to_string(&b)
            .unwrap()
            .replace(host, "http://HOST");
        let mut rows: serde_json::Map<String, Value> = serde_json::from_str(&raw).unwrap();
        for row in rows.values_mut() {
            for k in ["createTime", "updateTime"] {
                if let Some(v) = row[k].as_str().map(str::to_string) {
                    row[k] = mask_time(&v, start);
                }
            }
            for k in ["voices", "languages"] {
                if let Some(arr) = row.get_mut(k).and_then(Value::as_array_mut) {
                    arr.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                }
            }
            if let Some(arr) = row.get_mut("seasons").and_then(Value::as_array_mut) {
                arr.sort_by_key(Value::as_i64);
            }
        }
        buckets.insert(key, Value::Object(rows));
    }
    (Value::Object(buckets), Value::Object(index))
}

/// Живой API пишет число страниц в `meta.pagination.total_pages`; поля `last_page`,
/// которое читает Go, там нет, и Go обходит пустые страницы до `parseTo`.
#[tokio::test(flavor = "multi_thread")]
async fn total_pages_stop_the_crawl() {
    async fn site(State(meta): State<Arc<Mutex<(Value, u32)>>>) -> Response {
        let mut m = meta.lock().unwrap();
        m.1 += 1;
        json!({"data": [{"hash": format!("h{}", m.1)}], "meta": m.0})
            .to_string()
            .into_response()
    }
    let meta = Arc::new(Mutex::new((Value::Null, 0)));
    let app = axum::Router::new().fallback(site).with_state(meta.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    let live = json!({"total": 150, "per_page": 50, "current_page": 1, "total_pages": 3});
    for (m, pages, last) in [
        (json!({"pagination": live}), 3, 3),
        (json!({"pagination": live, "last_page": 2}), 2, 2),
        (json!({"pagination": null}), 5, 0),
        (json!({"pagination": {}}), 5, 0),
    ] {
        *meta.lock().unwrap() = (m.clone(), 0);
        let r = reply(&cron, "parseFrom=1&parseTo=5").await;
        assert_eq!(meta.lock().unwrap().1, pages, "{m}");
        assert_eq!(r["lastPage"], last, "{m}: {r}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("aniliberty", &mut want);
    let site: Shared = Arc::new(Mutex::new(Site {
        phase: "normal",
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), &work));
    let cron = setup(cfg.clone(), &db, &work);
    assert!(cron.has_route("aniliberty", "parse"));
    for op in ["parselatest", "parsealltask", "updatetasksparse"] {
        assert!(!cron.has_route("aniliberty", op), "{op}");
        assert!(
            cron.run("aniliberty", op, &parse_query("")).await.is_none(),
            "{op}"
        );
    }
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let set_phase = |p: &'static str| site.lock().unwrap().phase = p;
    let take = || Value::Array(std::mem::take(&mut site.lock().unwrap().requests));
    macro_rules! run {
        ($name:expr, $phase:expr, $query:expr) => {{
            set_phase($phase);
            let r = reply(&cron, $query).await;
            got.insert($name.to_string(), r);
            requests.insert($name.to_string(), take());
        }};
    }

    run!("first", "normal", "");
    run!("repeat", "normal", "parseFrom=1&parseTo=1");
    run!("range", "normal", "parseFrom=1&parseTo=5");
    run!("reverse", "normal", "parseFrom=3&parseTo=2");
    run!("from_only", "normal", "parseFrom=2");
    run!("to_only", "normal", "parseTo=2");
    run!("negative", "normal", "parseFrom=-1&parseTo=-5");
    run!("nometa", "nometa", "parseFrom=1&parseTo=3");
    run!("nullmeta", "nullmeta", "parseFrom=1&parseTo=2");
    run!("shrink", "shrink", "parseFrom=1&parseTo=5");
    run!("lowlast", "lowlast", "parseFrom=3&parseTo=5");
    run!("gap", "gap", "parseFrom=1&parseTo=5");
    run!("fail2", "fail2", "parseFrom=1&parseTo=3");
    // Последние страницы int64: обход кончается на MaxInt64 без переполнения.
    run!("maxpage", "normal", "parseFrom=9223372036854775807");
    run!(
        "maxrange",
        "normal",
        "parseFrom=9223372036854775806&parseTo=9223372036854775807"
    );
    // У h02 лишний тип: запись без изменений, но бакет пишется из-за h01, и
    // типы заменяются на месте.
    let naruto = name_to_hash("Наруто", "Naruto");
    let mut b = db.open_read(&naruto).unwrap();
    let url = format!("{host}/anime/releases/release/naruto?hash=h02");
    let mut row = b[&url].as_deref().unwrap().clone();
    row.insert("types".into(), json!(["anime", "serial", "extra"]));
    b.insert(url, Some(row.into()));
    db.save_bucket(&naruto, b, GoTime::now());
    // У h20 updateTime в макете с пробелом: смена сидов его не трогает, и
    // время бакета читается из него.
    let minus = name_to_hash("Минус ноль", "Minus Zero");
    let mut b = db.open_read(&minus).unwrap();
    let url = format!("{host}/anime/releases/release/h20?hash=h20");
    let mut row = b[&url].as_deref().unwrap().clone();
    row.insert("updateTime".into(), json!("2023-06-01 12:00:00"));
    b.insert(url, Some(row.into()));
    db.save_bucket(&minus, b, GoTime::now());
    // У h04 оригинала нет: его место занимает имя, и старый оригинал
    // перезаписывается.
    let russian = name_to_hash("Только русское", "Только русское");
    let mut b = db.open_read(&russian).unwrap();
    let url = format!("{host}/anime/releases/release/h04?hash=h04");
    let mut row = b[&url].as_deref().unwrap().clone();
    row.insert("originalname".into(), json!("Старое имя"));
    b.insert(url, Some(row.into()));
    db.save_bucket(&russian, b, GoTime::now());
    run!("changed", "changed", "");
    run!("dupdata", "dupdata", "");
    for phase in [
        "dupnull",
        "badjson",
        "typeerr",
        "typeerr_deep",
        "floatint",
        "expint",
        "bigint",
        "strmeta",
        "strval",
        "nulljson",
        "nulldata",
        "emptydata",
        "ws",
        "empty",
        "trailing",
        "bom",
        "status503",
        "status404",
    ] {
        run!(phase, phase, "");
    }

    // Второй прогон, пока первый ждёт ответа: «work».
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = site.lock().unwrap();
        s.held = Some((held.clone(), release.clone()));
        s.phase = "hold";
    }
    let first = {
        let cron = cron.clone();
        tokio::spawn(async move { reply(&cron, "").await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&cron, "").await);
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    requests.insert("held".into(), take());

    let mut disabled = config(&host);
    disabled.disable_trackers = vec!["rutor".into(), "  AniLiberty ".into()];
    let other = setup(disabled, &db, &work);
    got.insert("disabled".into(), reply(&other, "").await);
    let other = setup(config("  /  "), &db, &work);
    got.insert("conf".into(), reply(&other, "").await);
    set_phase("normal");
    let other = setup(config(&format!(" {host}// ")), &db, &work);
    got.insert("slash".into(), reply(&other, "parseFrom=3&parseTo=3").await);
    requests.insert("slash".into(), take());
    let other = setup(config("http://127.0.0.1:1"), &db, &work);
    got.insert("refused".into(), reply(&other, "").await);

    let log = std::fs::read_to_string(work.join("log/aniliberty.log")).unwrap();
    let mut lines: Vec<String> = log
        .replace(&host, "http://HOST")
        .trim()
        .lines()
        .map(|l| l.split_once(" | ").map_or(l, |(_, rest)| rest).to_string())
        .collect();
    lines.sort();
    let requests: Value = serde_json::from_str(
        &Value::Object(requests)
            .to_string()
            .replace(&host, "http://HOST"),
    )
    .unwrap();
    got.insert("requests".into(), requests);
    got.insert("log".into(), json!(lines));
    let (buckets, index) = dump(&db, &host, start);
    got.insert("buckets".into(), buckets);
    got.insert("index".into(), index);

    for name in FOREIGN_ERRORS {
        let e = got[name]["error"].as_str().unwrap_or("");
        assert!(!e.is_empty(), "{name}: no error");
        got.get_mut(name).unwrap()["error"] = json!("<error>");
    }
    for name in FOREIGN_ERRORS {
        want[name]["error"] = json!("<error>");
    }
    let want = want.as_object().unwrap();
    let keys: std::collections::BTreeSet<&String> = want.keys().chain(got.keys()).collect();
    for key in keys {
        if key == "buckets" {
            let (w, g) = (&want[key], &got[key]);
            let names: std::collections::BTreeSet<&String> = w
                .as_object()
                .unwrap()
                .keys()
                .chain(g.as_object().unwrap().keys())
                .collect();
            for b in names {
                assert_eq!(g.get(b), w.get(b), "bucket {b}");
            }
            continue;
        }
        assert_eq!(got.get(key), want.get(key), "{key}");
    }
}

/// Пауза `parseDelay` — перед каждой страницей, кроме первой.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    async fn site(State(log): State<Arc<PauseLog>>, uri: Uri) -> Response {
        let page = parse_query(uri.query().unwrap_or("")).get("page");
        log.request(format!("page {page}"));
        let name = format!("p{page}.json");
        ([(header::CONTENT_TYPE, "application/json")], fixture(&name)).into_response()
    }
    let log: Arc<PauseLog> = Arc::default();
    let app = axum::Router::new().fallback(site).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&format!("http://{addr}"));
    cfg.trackers.aniliberty.parse_delay = 400;
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    cron.ctx().record_pauses(log.clone());
    let r = reply(&cron, "parseFrom=1&parseTo=9").await;
    assert_eq!(r["lastPage"], 3, "{r}");
    assert_eq!(
        log.take(),
        ["page 1", "pause 400", "page 2", "pause 400", "page 3"]
    );
}
