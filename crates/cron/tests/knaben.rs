//! knaben: `/cron/knaben/parse` против поддельного `POST /v1` и сверка с
//! настоящим Go-парсером (`tests/golden/knaben.json`,
//! `tools/cron-golden/knaben.go`): ответы, каждый запрос к API (тело,
//! заголовки) и каждое скачивание, журнал, база и время бакетов в индексе.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::{parse_query, query_escape};
use ulov_filedb::{Db, name_to_hash};

#[path = "support/names.rs"]
mod names;

/// Ответы, текст ошибки которых — от HTTP-клиента Go.
const FOREIGN_ERRORS: [&str; 1] = ["refused"];
/// Ответы с ошибкой разбора JSON: текст у Go свой (`encoding/json`), здесь —
/// от serde. Код и `status` сравниваются.
const JSON_ERRORS: [&str; 11] = [
    "array",
    "badjson",
    "bigint",
    "bom",
    "empty",
    "floatint",
    "html",
    "trailing",
    "typeerr",
    "typeerr_deep",
    "ws",
];

fn fixture(name: &str, host: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/knaben")
        .join(name);
    let text = std::fs::read_to_string(path).ok()?;
    let text = text
        .replace("%HOSTPORT%", host.trim_start_matches("http://"))
        .replace("%HOST%", host);
    let mut out = Vec::new();
    let mut parts = text.split("%BADUTF8%");
    out.extend_from_slice(parts.next().unwrap().as_bytes());
    for p in parts {
        out.extend_from_slice(b"\xF0\x9F\x98");
        out.extend_from_slice(p.as_bytes());
    }
    Some(out)
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/knaben.json");
    let mut golden: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    names::translate("knaben", &mut golden);
    golden
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("knaben must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `knabenSite` генератора.
#[derive(Default)]
struct Site {
    host: String,
    phase: &'static str,
    api: Vec<Value>,
    downloads: Vec<Value>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
}

type Shared = Arc<Mutex<Site>>;

fn header_str(h: &HeaderMap, name: header::HeaderName) -> String {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// Ответ фазы full, как `knabenFull`: две раздачи на любой from.
fn full(from: &str) -> String {
    let hits: Vec<String> = ["A", "B"]
        .iter()
        .map(|side| {
            let hash: String = format!("{side}{from}")
                .bytes()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!(
                r#"{{"title":"Full {from} {side}","magnetUrl":"magnet:?xt=urn:btih:{hash}","details":"https://knaben.example/full/{from}/{side}","categoryId":[3000000],"date":"2022-01-01T00:00:00Z","tracker":"1337x"}}"#
            )
        })
        .collect();
    format!(r#"{{"hits":[{}]}}"#, hits.join(","))
}

fn download(site: &Shared, uri: &Uri, method: &Method, headers: &HeaderMap) -> Response {
    site.lock().unwrap().downloads.push(json!({
        "method": method.as_str(),
        "uri": uri.path_and_query().unwrap().as_str(),
        "accept": header_str(headers, header::ACCEPT),
        "cookie": header_str(headers, header::COOKIE),
    }));
    let name = uri.path().trim_start_matches("/dl/");
    match name {
        "404" => (StatusCode::NOT_FOUND, "404 page not found\n").into_response(),
        "503" => (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response(),
        "html" => (
            [(header::CONTENT_TYPE, "text/html")],
            "<!DOCTYPE html><html><body>Not a torrent</body></html>",
        )
            .into_response(),
        "t404" => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/x-bittorrent")],
            "d8:announce13:http://t/annc4:infod6:lengthi1e4:name4:t404ee",
        )
            .into_response(),
        "noinfo" => (
            [(header::CONTENT_TYPE, "application/x-bittorrent")],
            "d8:announce13:http://t/annce",
        )
            .into_response(),
        _ => {
            let file = format!("knaben-{name}.mkv");
            (
                [(header::CONTENT_TYPE, "application/x-bittorrent")],
                format!(
                    "d8:announce13:http://t/annc13:announce-listll13:http://t/anncel17:udp://u.example:1ee4:infod6:lengthi1e4:name{}:{file}ee",
                    file.len()
                ),
            )
                .into_response()
        }
    }
}

async fn handle(
    State(site): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.path().starts_with("/dl/") {
        return download(&site, &uri, &method, &headers);
    }
    let (phase, held, host) = {
        let mut s = site.lock().unwrap();
        s.api.push(json!({
            "method": method.as_str(),
            "uri": uri.path_and_query().unwrap().as_str(),
            "body": String::from_utf8_lossy(&body),
            "content_type": header_str(&headers, header::CONTENT_TYPE),
            "accept": header_str(&headers, header::ACCEPT),
            "accept_language": header_str(&headers, header::ACCEPT_LANGUAGE),
            "user_agent": header_str(&headers, header::USER_AGENT),
            "cookie": header_str(&headers, header::COOKIE),
        }));
        (s.phase, s.held.clone(), s.host.clone())
    };
    if uri.path() != "/v1" {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    }
    let params: serde_json::Map<String, Value> = serde_json::from_slice(&body).unwrap();
    let from = params["from"].to_string();
    let send = |b: Vec<u8>| ([(header::CONTENT_TYPE, "application/json")], b).into_response();
    let busy = || (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
    match phase {
        "full" => send(full(&from).into_bytes()),
        "hold" => {
            let (held, release) = held.unwrap();
            held.notify_one();
            release.notified().await;
            send(br#"{"hits":[]}"#.to_vec())
        }
        "status429" => (StatusCode::TOO_MANY_REQUESTS, "Too Many Requests").into_response(),
        "status503" => busy(),
        "empty" => send(Vec::new()),
        "fail2" if from != "0" => busy(),
        "fail2" => send(fixture("fail2_0.json", &host).unwrap()),
        phase => send(
            fixture(&format!("{phase}_{from}.json"), &host)
                .unwrap_or_else(|| br#"{"hits":[]}"#.to_vec()),
        ),
    }
}

async fn serve_site(site: Shared) -> String {
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let host = format!("http://{addr}");
    site.lock().unwrap().host = host.clone();
    host
}

fn config(host: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.knaben;
    ts.host = host.into();
    ts.parse_delay = 0;
    ts.log = true;
    cfg.log_parsers = true;
    cfg
}

fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> Arc<Cron> {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db.clone(), fetcher, data);
    cron.ctx().skip_fixed_pauses();
    cron
}

/// Параметры прогона, как `knabenArgs` генератора. `None` — параметра в
/// адресе нет (у обработчика Go свои значения по умолчанию).
#[derive(Default, Clone, Copy)]
struct Args<'a> {
    from: Option<i64>,
    size: Option<i64>,
    pages: Option<i64>,
    query: Option<&'a [u8]>,
    hours: Option<i64>,
    order_by: Option<&'a str>,
    categories: Option<&'a str>,
}

fn query_string(a: Args) -> String {
    let mut parts = Vec::new();
    let mut int = |k: &str, v: Option<i64>| {
        if let Some(v) = v {
            parts.push(format!("{k}={v}"));
        }
    };
    int("from", a.from);
    int("size", a.size);
    int("pages", a.pages);
    int("hours", a.hours);
    let mut text = |k: &str, v: Option<&[u8]>| {
        if let Some(v) = v {
            parts.push(format!("{k}={}", query_escape(v)));
        }
    };
    text("query", a.query);
    text("orderBy", a.order_by.map(str::as_bytes));
    text("categories", a.categories.map(str::as_bytes));
    parts.join("&")
}

/// Ответ маршрута, как `knabenReply` генератора: код и тело.
async fn reply(cron: &Cron, a: Args<'_>) -> Value {
    let r = cron
        .run("knaben", "parse", &parse_query(&query_string(a)))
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
    let mut buckets = serde_json::Map::new();
    let mut index = serde_json::Map::new();
    for (key, info) in db.master_entries() {
        let when = gotime::format_rfc3339_nano(info.update_time);
        index.insert(key.clone(), mask_time(&when, start));
        let b = db.open_read(&key).unwrap();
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

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let want = golden();
    let site: Shared = Arc::new(Mutex::new(Site {
        phase: "normal",
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    let cfg = config(&host);
    let db = Arc::new(Db::open(cfg.clone(), &work).unwrap());
    let cron = setup(cfg.clone(), &db, &work);
    assert!(cron.has_route("knaben", "parse"));
    for op in ["parselatest", "parsealltask", "updatetasksparse"] {
        assert!(!cron.has_route("knaben", op), "{op}");
        assert!(
            cron.run("knaben", op, &parse_query("")).await.is_none(),
            "{op}"
        );
    }
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let set_phase = |p: &'static str| site.lock().unwrap().phase = p;
    let take = || {
        let mut s = site.lock().unwrap();
        json!({
            "api": std::mem::take(&mut s.api),
            "downloads": std::mem::take(&mut s.downloads),
        })
    };
    macro_rules! run {
        ($name:expr, $phase:expr, $args:expr) => {{
            set_phase($phase);
            let r = reply(&cron, $args).await;
            got.insert($name.to_string(), r);
            requests.insert($name.to_string(), take());
        }};
    }
    let d = Args::default();
    let a = |from, size, pages, query: &'static [u8], hours, order_by, categories| Args {
        from: Some(from),
        size: Some(size),
        pages: Some(pages),
        query: Some(query),
        hours: Some(hours),
        order_by: Some(order_by),
        categories: Some(categories),
    };

    run!("first", "normal", d);
    run!("repeat", "normal", d);
    run!(
        "paging",
        "paging",
        a(
            10,
            2,
            3,
            "  Матрица <&> \u{2028} ".as_bytes(),
            2,
            " Seeders ",
            "2001000, 3001000;x"
        )
    );
    run!("pages", "pages", a(0, 2, 3, b"", 0, "PEERS", "x"));
    run!("pages_cap", "full", a(5, 2, 11, b"", 0, "foo", ";;"));
    run!("size_min", "full", a(0, 0, 0, b"", -3, "", "+5,-7 9"));
    run!(
        "size_max",
        "full",
        a(-3, 301, 1, b"", 0, "date", "\t2003000\t")
    );
    run!(
        "from_wrap",
        "full",
        a(i64::MAX - 1, 2, 2, b"", 0, "date", "")
    );
    run!(
        "hours_wrap",
        "emptyhits",
        a(0, 300, 1, b"", 2562047788015216, "date", "")
    );
    run!(
        "hours_max",
        "emptyhits",
        a(0, 300, 1, b"", 2562047788015215, "date", "")
    );
    run!(
        "hours_negwrap",
        "emptyhits",
        a(0, 300, 1, b"", -2562047788015216, "date", "")
    );
    let size_only = Args {
        size: Some(2),
        ..Args::default()
    };
    run!("pages_default", "full", size_only);
    run!(
        "query_bytes",
        "emptyhits",
        a(
            0,
            300,
            1,
            b" \xc2\xa0\xff a\xf0\x9f\x98 b\xef\xbf\xbd\x00\"\\ \t",
            0,
            "date",
            ""
        )
    );
    run!("short", "short", a(0, 3, 5, b"", 0, "date", ""));
    run!("fail2", "fail2", a(0, 2, 3, b"", 0, "date", ""));

    // У r01 лишний тип: запись без изменений, но бакет пишется из-за r03, и
    // типы заменяются на месте. У t06 magnet пропал: .torrent качается снова.
    let repeat = name_to_hash("Repeat Me", "Repeat Me");
    let mut b = db.open_read(&repeat).unwrap();
    let url = "https://knaben.example/d/r01".to_string();
    let mut row = b[&url].as_deref().unwrap().clone();
    row.insert("types".into(), json!(["serial", "extra"]));
    b.insert(url, Some(row.into()));
    db.save_bucket(&repeat, b, GoTime::now()).unwrap();
    let upper = name_to_hash("Torrent Upper Scheme", "Torrent Upper Scheme");
    let mut b = db.open_read(&upper).unwrap();
    let url = "https://knaben.example/d/t06".to_string();
    let mut row = b[&url].as_deref().unwrap().clone();
    row.insert("magnet".into(), json!(""));
    b.insert(url, Some(row.into()));
    db.save_bucket(&upper, b, GoTime::now()).unwrap();
    run!("changed", "changed", d);

    for phase in [
        "dupkeys",
        "duphitsnull",
        "nulljson",
        "nullhits",
        "emptyhits",
        "badjson",
        "typeerr",
        "typeerr_deep",
        "floatint",
        "bigint",
        "trailing",
        "bom",
        "ws",
        "html",
        "array",
        "empty",
        "status429",
        "status503",
    ] {
        run!(phase, phase, d);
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
        tokio::spawn(async move { reply(&cron, d).await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&cron, d).await);
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    requests.insert("held".into(), take());

    let other = setup(config("  "), &db, &work);
    got.insert("conf".into(), reply(&other, d).await);
    set_phase("emptyhits");
    let other = setup(config(&format!("{host}///")), &db, &work);
    got.insert("slash".into(), reply(&other, d).await);
    requests.insert("slash".into(), take());
    let other = setup(config("http://127.0.0.1:1"), &db, &work);
    got.insert("refused".into(), reply(&other, d).await);

    let hostport = host.trim_start_matches("http://");
    let mask = |s: &str| s.replace(&host, "http://HOST").replace(hostport, "HOST");
    let log = std::fs::read_to_string(work.join("log/knaben.log")).unwrap();
    let mut lines: Vec<String> = mask(&log)
        .trim()
        .lines()
        .map(|l| l.split_once(" | ").map_or(l, |(_, rest)| rest).to_string())
        .collect();
    lines.sort();
    let requests: Value =
        serde_json::from_str(&mask(&Value::Object(requests).to_string())).unwrap();
    got.insert("requests".into(), requests);
    got.insert("log".into(), json!(lines));
    let (buckets, index) = dump(&db, &host, start);
    got.insert("buckets".into(), buckets);
    got.insert("index".into(), index);

    let mut want = want;
    for name in FOREIGN_ERRORS.iter().chain(&JSON_ERRORS) {
        let e = got[*name]["error"].as_str().unwrap_or("");
        assert!(!e.is_empty(), "{name}: no error");
        got.get_mut(*name).unwrap()["error"] = json!("<error>");
        want[*name]["error"] = json!("<error>");
    }
    // Осознанное отличие от Go: разрешение из названия главнее категории.
    let mut other = 0;
    for bucket in want["buckets"].as_object_mut().unwrap().values_mut() {
        for row in bucket.as_object_mut().unwrap().values_mut() {
            let title = row["title"].as_str().unwrap();
            let own = [("2160p", 2160), ("1080p", 1080), ("720p", 720)];
            if let Some((_, q)) = own.iter().find(|(tag, _)| title.contains(tag))
                && row["quality"] != *q
            {
                row["quality"] = json!(q);
                other += 1;
            }
        }
    }
    assert_eq!(other, 7);
    // Время ключа база хранит с точностью до 100 нс.
    let when = want.pointer_mut("/index/datefromlastseen:datefromlastseen");
    assert_eq!(
        when.map(|t| std::mem::replace(t, json!("2024-03-02T11:00:00.1234567Z"))),
        Some(json!("2024-03-02T11:00:00.123456789Z"))
    );
    let want = want.as_object().unwrap();
    let keys: std::collections::BTreeSet<&String> = want.keys().chain(got.keys()).collect();
    for key in keys {
        if key == "buckets" || key == "requests" {
            let (w, g) = (&want[key], &got[key]);
            let names: std::collections::BTreeSet<&String> = w
                .as_object()
                .unwrap()
                .keys()
                .chain(g.as_object().unwrap().keys())
                .collect();
            for b in names {
                assert_eq!(g.get(b), w.get(b), "{key} {b}");
            }
            continue;
        }
        assert_eq!(got.get(key), want.get(key), "{key}");
    }
}

/// Перед каждым запросом к API и каждым скачиванием — `parseDelay`, но не
/// меньше 500 мс.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    async fn site(State(log): State<Arc<PauseLog>>, uri: Uri, headers: HeaderMap) -> Response {
        log.request(uri.path());
        if uri.path().starts_with("/dl/") {
            return (
                [(header::CONTENT_TYPE, "application/x-bittorrent")],
                "d8:announce13:http://t/annc4:infod6:lengthi1e4:name1:xee",
            )
                .into_response();
        }
        let hits: Vec<String> = (0..2)
            .map(|i| {
                format!(
                    r#"{{"title":"Delay {i}","link":"http://{}/dl/{i}","details":"https://knaben.example/delay/{i}"}}"#,
                    header_str(&headers, header::HOST)
                )
            })
            .collect();
        (
            [(header::CONTENT_TYPE, "application/json")],
            format!(r#"{{"hits":[{}]}}"#, hits.join(",")),
        )
            .into_response()
    }
    let log: Arc<PauseLog> = Arc::default();
    let app = axum::Router::new().fallback(site).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    for (delay, pause) in [
        (0, "pause 500"),
        (300, "pause 500"),
        (500, "pause 500"),
        (700, "pause 700"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = config(&format!("http://{addr}"));
        cfg.trackers.knaben.parse_delay = delay;
        let db = Arc::new(Db::open(cfg.clone(), root.path()).unwrap());
        let fetcher = Fetcher::new(cfg.clone(), root.path(), Arc::new(NoFlare));
        let cron = Cron::new(cfg, db.clone(), fetcher, root.path());
        cron.ctx().record_pauses(log.clone());
        let r = reply(&cron, Args::default()).await;
        assert_eq!(r["fetched"], 2, "{r}");
        assert_eq!(
            log.take(),
            [pause, "/v1", pause, "/dl/0", pause, "/dl/1"],
            "{delay}"
        );
    }
}

/// Раздачу, которую записал парсер самого трекера, поисковик не переписывает:
/// адрес у них общий, а имена и название — разные.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_the_tracker_itself_is_left_alone() {
    async fn site(uri: Uri) -> Response {
        assert_eq!(uri.path(), "/v1");
        let hits: Vec<String> = ["own", "ours", "nobody", "new"]
            .iter()
            .map(|id| {
                format!(
                    r#"{{"title":"Same Name","details":"https://site.example/{id}","seeders":9,"magnetUrl":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"}}"#
                )
            })
            .collect();
        (
            [(header::CONTENT_TYPE, "application/json")],
            format!(r#"{{"hits":[{}]}}"#, hits.join(",")),
        )
            .into_response()
    }
    let app = axum::Router::new().fallback(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::open(cfg.clone(), root.path()).unwrap());
    let key = ulov_filedb::name_to_hash("Same Name", "Same Name");
    let row = |id: &str, tracker: &str| {
        let url = format!("https://site.example/{id}");
        let row = json!({
            "url": url, "trackerName": tracker, "title": "Same Name [old]", "sid": 1,
            "name": "Same Name", "originalname": "Same Name", "types": ["movie"],
            "magnet": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "createTime": "2020-01-01T00:00:00Z", "updateTime": "2020-01-01T00:00:00Z",
        });
        (url, Some(Arc::new(row.as_object().unwrap().clone())))
    };
    let old = [
        row("own", "rutracker"),
        row("ours", "knaben"),
        row("nobody", ""),
    ];
    db.save_bucket(&key, old.into(), GoTime::now()).unwrap();
    let cron = setup(cfg, &db, root.path());
    let r = reply(&cron, Args::default()).await;
    assert_eq!(
        (&r["added"], &r["updated"], &r["skipped"]),
        (&json!(1), &json!(2), &json!(1)),
        "{r}"
    );
    let got: Vec<_> = db
        .open_read(&key)
        .unwrap()
        .values()
        .map(|t| {
            let t = t.as_ref().unwrap();
            (t["trackerName"].clone(), t["sid"].clone())
        })
        .collect();
    let want = [
        ("knaben", 9),
        ("knaben", 9),
        ("knaben", 9),
        ("rutracker", 1),
    ];
    assert_eq!(got, want.map(|(t, s)| (json!(t), json!(s))));
}


/// Один URL фильма, разные infohash: старую запись не перезаписываем,
/// повторный опрос в обратном порядке меняет статистику, но не число записей.
#[tokio::test(flavor = "multi_thread")]
async fn shared_details_preserve_distinct_releases() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DETAILS: &str = "https://source.example/movie/example-film";
    const HD: &str = "0123456789abcdef0123456789abcdef01234567";
    const SD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    async fn site(State(phase): State<Arc<AtomicUsize>>, uri: Uri) -> Response {
        assert_eq!(uri.path(), "/v1");
        let phase = phase.fetch_add(1, Ordering::SeqCst);
        let hit = |quality, hash, seeders, with_magnet| {
            let magnet = if with_magnet {
                format!("magnet:?xt=urn:btih:{hash}")
            } else {
                String::new()
            };
            json!({
                "title": format!("Example Film (2024) {quality}p WEBRip -YTS"),
                "details": DETAILS,
                "tracker": "YTS",
                "hash": hash,
                "magnetUrl": magnet,
                "seeders": seeders,
                "categoryId": [3001000],
                "date": "2024-01-01T00:00:00Z",
            })
        };
        let hd = hit(1080, HD, if phase == 2 { 280 } else { 190 }, true);
        let sd = hit(720, SD, if phase == 2 { 170 } else { 160 }, phase != 2);
        let hits = match phase {
            0 => vec![hd],
            1 => vec![sd, hd],
            _ => vec![hd, sd],
        };
        axum::Json(json!({"hits": hits})).into_response()
    }

    let phase = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().fallback(site).with_state(phase.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::open(cfg.clone(), root.path()).unwrap());
    let cron = setup(cfg, &db, root.path());
    let key = name_to_hash("Example Film", "Example Film");
    let variant = format!("{DETAILS}#ulov-btih={SD}");

    let first = reply(&cron, Args::default()).await;
    assert_eq!(first["added"], 1, "{first}");
    assert_eq!(db.open_read(&key).unwrap().len(), 1);
    let second = reply(&cron, Args::default()).await;
    assert_eq!(second["added"], 1, "{second}");
    assert_eq!(db.open_read(&key).unwrap().len(), 2);

    let third = reply(&cron, Args::default()).await;
    assert_eq!(third["added"], 0, "{third}");
    assert_eq!(third["failed"], 0, "{third}");
    let rows = db.open_read(&key).unwrap();
    assert_eq!(rows.len(), 2);
    for (url, hash, quality, seeds) in [(DETAILS, HD, 1080, 280), (variant.as_str(), SD, 720, 170)] {
        let row = rows[url].as_deref().unwrap();
        assert_eq!(row["url"], url);
        assert_eq!(row["magnet"], format!("magnet:?xt=urn:btih:{hash}"));
        assert_eq!(row["quality"], quality);
        assert_eq!(row["sid"], seeds);
        assert!(!row.contains_key("_knaben_shared_details"));
        assert!(!row.contains_key("_knaben_hash"));
    }
    assert_eq!(phase.load(Ordering::SeqCst), 3);
}
