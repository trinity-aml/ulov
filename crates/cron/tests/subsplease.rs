//! subsplease: обе операции `/cron/subsplease/*` против поддельного сайта и
//! сверка с настоящим Go-парсером (`tests/golden/subsplease.json`,
//! `tools/cron-golden`): ответы, запросы, checkpoint и база.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use jiff::tz::TimeZone;
use serde_json::{Map, Value, json};
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/subsplease")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/subsplease.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local subsplease must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    LatestOld,
    LatestNew,
    LatestClamp,
    LatestFirstHttp503,
    LatestFirstMalformed,
    LatestLateHttp503,
    LatestLateMalformed,
    LatestEmptyPage,
    LatestFirstLimitReached,
    ShowsOld,
    ShowsNew,
    ShowsScheduleHttp503,
    ShowsIndexHttp503,
    ShowsNoSid,
    ShowsApiHttp503,
    ShowsApiLimitReached,
    ShowsEmptyCatalog,
    LatestFirstHttp404,
}

#[derive(Default)]
struct RequestCounts {
    latest: i64,
    latest_pages: Vec<String>,
    schedule: i64,
    index: i64,
    show_page: i64,
    show_api: i64,
}

impl RequestCounts {
    fn value(self) -> Value {
        json!({
            "latest": self.latest,
            "latest_pages": self.latest_pages,
            "schedule": self.schedule,
            "index": self.index,
            "show_page": self.show_page,
            "show_api": self.show_api,
        })
    }
}

struct Shared {
    phase: Phase,
    requests: RequestCounts,
    /// Заголовок Accept первого запроса каждого вида.
    accept: BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
enum RequestKind {
    Schedule,
    Index,
    ShowPage,
    ShowApi,
}

#[derive(Clone)]
struct Site {
    shared: Arc<Mutex<Shared>>,
    /// Запросы вперемешку с паузами (`delays_like_go`).
    pauses: Arc<PauseLog>,
    latest_old: Arc<str>,
    latest_new: Arc<str>,
    schedule: Arc<str>,
    index: Arc<str>,
    show_page: Arc<str>,
    show_old: Arc<str>,
    show_new: Arc<str>,
}

impl Site {
    fn new() -> Site {
        let latest = fixture("latest.json");
        let synthetic_latest = fixture("synthetic_latest.json");
        let show_old = fixture("show_sid96.json");
        Site {
            shared: Arc::new(Mutex::new(Shared {
                phase: Phase::LatestOld,
                requests: RequestCounts::default(),
                accept: BTreeMap::new(),
            })),
            pauses: Arc::default(),
            latest_old: latest_body(&latest, &synthetic_latest, false).into(),
            latest_new: latest_body(&latest, &synthetic_latest, true).into(),
            schedule: fixture("schedule.json").into(),
            index: index_body(
                &fixture("shows_index.html"),
                &fixture("synthetic_shows.html"),
            )
            .into(),
            show_page: fixture("show_page_sid96.html").into(),
            show_new: updated_show(&show_old).into(),
            show_old: show_old.into(),
        }
    }

    fn set_phase(&self, phase: Phase) {
        self.shared.lock().unwrap().phase = phase;
    }

    fn phase(&self) -> Phase {
        self.shared.lock().unwrap().phase
    }

    fn count(&self, kind: RequestKind) {
        let mut shared = self.shared.lock().unwrap();
        match kind {
            RequestKind::Schedule => shared.requests.schedule += 1,
            RequestKind::Index => shared.requests.index += 1,
            RequestKind::ShowPage => shared.requests.show_page += 1,
            RequestKind::ShowApi => shared.requests.show_api += 1,
        }
    }

    fn count_latest(&self, page: String) {
        let mut shared = self.shared.lock().unwrap();
        shared.requests.latest += 1;
        shared.requests.latest_pages.push(page);
    }

    fn note_accept(&self, kind: &str, headers: &HeaderMap) {
        let accept = headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut shared = self.shared.lock().unwrap();
        shared.accept.entry(kind.into()).or_insert(accept);
    }

    fn take_requests(&self) -> Value {
        let mut shared = self.shared.lock().unwrap();
        std::mem::take(&mut shared.requests).value()
    }
}

/// Добавляет к настоящему снимку две контролируемые раздачи. У Stable второй
/// обход ничего не меняет, у Mutable URL остаётся прежним, а magnet меняется.
fn latest_body(snapshot: &str, synthetic: &str, updated: bool) -> String {
    let mut root: Map<String, Value> = serde_json::from_str(snapshot).unwrap();
    let (hash, size) = if updated {
        (
            "3333333333333333333333333333333333333333",
            (3_i64 << 30) + 1,
        )
    } else {
        ("2222222222222222222222222222222222222222", 3_i64 << 30)
    };
    let synthetic = synthetic
        .replace("%MUTABLE_HASH%", hash)
        .replace("%MUTABLE_SIZE%", &size.to_string());
    let added: Map<String, Value> = serde_json::from_str(&synthetic).unwrap();
    root.extend(added);
    serde_json::to_string(&root).unwrap()
}

fn index_body(snapshot: &str, synthetic: &str) -> String {
    format!("{snapshot}\n{synthetic}")
}

fn updated_show(body: &str) -> String {
    const OLD_SIZE: &str = "xl=16444053233";
    assert_eq!(body.matches(OLD_SIZE).count(), 1);
    body.replacen(OLD_SIZE, "xl=16444053234", 1)
}

fn mini_schedule(slug: &str) -> String {
    json!({"schedule": {"Monday": [{"page": slug}]}}).to_string()
}

fn mini_index(slug: &str) -> String {
    format!(r#"<a href="/shows/{slug}/">show</a>"#)
}

fn typed_response(content_type: &'static str, body: impl Into<String>) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body.into()).into_response()
}

fn json_response(body: impl Into<String>) -> Response {
    typed_response("application/json", body)
}

fn html_response(body: impl Into<String>) -> Response {
    typed_response("text/html; charset=utf-8", body)
}

fn status_response(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<String>,
) -> Response {
    let mut response = typed_response(content_type, body);
    *response.status_mut() = status;
    response
}

/// Тот же сайт, что у `subspleaseServer` в tools/cron-golden/subsplease.go.
async fn handle_site(
    State(site): State<Site>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if method != Method::GET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let query = parse_query(uri.query().unwrap_or_default());
    site.pauses.request(uri.to_string());

    if uri.path().starts_with("/api/") {
        if query.get("tz") != "UTC" {
            return StatusCode::NOT_FOUND.into_response();
        }
        return match query.get("f").as_str() {
            "latest" => {
                let page = query.get("p");
                let page = if page.is_empty() { "0" } else { page.as_str() };
                site.count_latest(page.to_owned());
                site.note_accept("latest", &headers);
                let phase = site.phase();
                match (phase, page) {
                    (Phase::LatestFirstHttp404, _) => StatusCode::NOT_FOUND.into_response(),
                    (Phase::LatestFirstHttp503, _) => status_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "application/json",
                        site.latest_new.as_ref().to_owned(),
                    ),
                    (Phase::LatestFirstMalformed, _) => json_response("{"),
                    (Phase::LatestFirstLimitReached, _) => {
                        json_response(r#"{"status":"limit_reached"}"#)
                    }
                    (Phase::LatestLateHttp503, "1") => status_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "application/json",
                        site.latest_new.as_ref().to_owned(),
                    ),
                    (Phase::LatestLateMalformed, "1") => json_response("{"),
                    (Phase::LatestEmptyPage, "1") => json_response("[]"),
                    (Phase::LatestOld, _) => json_response(site.latest_old.as_ref().to_owned()),
                    _ => json_response(site.latest_new.as_ref().to_owned()),
                }
            }
            "schedule" => {
                site.count(RequestKind::Schedule);
                site.note_accept("schedule", &headers);
                match site.phase() {
                    Phase::ShowsScheduleHttp503 => status_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "application/json",
                        mini_schedule("schedule-only"),
                    ),
                    Phase::ShowsIndexHttp503 => json_response(mini_schedule("index-only")),
                    Phase::ShowsNoSid => json_response(mini_schedule("no-sid")),
                    Phase::ShowsApiHttp503 => json_response(mini_schedule("api-error")),
                    Phase::ShowsApiLimitReached => json_response(mini_schedule("rate-limited")),
                    Phase::ShowsEmptyCatalog => json_response(r#"{"schedule":{}}"#),
                    _ => json_response(site.schedule.as_ref().to_owned()),
                }
            }
            "show" => {
                site.count(RequestKind::ShowApi);
                site.note_accept("show_api", &headers);
                match query.get("sid").as_str() {
                    "96" => {
                        let body = if site.phase() == Phase::ShowsNew {
                            site.show_new.as_ref()
                        } else {
                            site.show_old.as_ref()
                        };
                        json_response(body.to_owned())
                    }
                    // Пустой JSON — успешное шоу без строк.
                    "9001" => json_response(""),
                    "9002" => json_response("{"),
                    "3000" => json_response("[]"),
                    "9003" => json_response("[]"),
                    "9100" => status_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "application/json",
                        site.show_old.as_ref().to_owned(),
                    ),
                    "9101" => json_response(r#"{"status":"limit_reached"}"#),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        };
    }

    if uri.path() == "/shows/" {
        site.count(RequestKind::Index);
        site.note_accept("index", &headers);
        return match site.phase() {
            Phase::ShowsScheduleHttp503 => html_response(mini_index("catalog-only")),
            Phase::ShowsIndexHttp503 => status_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "text/html; charset=utf-8",
                mini_index("index-only"),
            ),
            Phase::ShowsEmptyCatalog
            | Phase::ShowsNoSid
            | Phase::ShowsApiHttp503
            | Phase::ShowsApiLimitReached => html_response(""),
            _ => html_response(site.index.as_ref().to_owned()),
        };
    }
    let Some(slug) = uri
        .path()
        .strip_prefix("/shows/")
        .and_then(|rest| rest.strip_suffix('/'))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if slug.is_empty() || slug.contains('/') {
        return StatusCode::NOT_FOUND.into_response();
    }
    if slug == "kore-kaite-shine" {
        // Соединение рвётся посреди ответа. Такой запрос не считаем:
        // net/http и hyper повторяют транспортные ошибки по-разному.
        let broken = futures_util::stream::once(async {
            Err::<Bytes, std::io::Error>(std::io::Error::other("abort"))
        });
        return Body::from_stream(broken).into_response();
    }

    site.count(RequestKind::ShowPage);
    site.note_accept("show_page", &headers);
    match slug {
        "link-click-s3" => html_response(site.show_page.as_ref().to_owned()),
        "tensei-shitara-slime-datta-ken-s4" => status_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "text/html; charset=utf-8",
            r#"<table id="show-release-table" sid="9003">"#,
        ),
        "nige-jouzu-no-wakagimi-s2" => {
            html_response(r#"<table id="show-release-table" sid="9001">"#)
        }
        "hell-mode-s2" => html_response(r#"<table sid="9002" id="show-release-table">"#),
        "no-sid" => html_response("<html>missing sid</html>"),
        "api-error" => html_response(r#"<table id="show-release-table" sid="9100">"#),
        "rate-limited" => html_response(r#"<table id="show-release-table" sid="9101">"#),
        // Остальные строки дешёво и успешно двигают checkpoint, не
        // добавляя раздач в базу.
        _ => html_response(r#"<table id="show-release-table" sid="3000">"#),
    }
}

async fn serve_site(site: Site) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(handle_site).with_state(site);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.subs_please.host = host.into();
    cfg.trackers.subs_please.alias = String::new();
    cfg.trackers.subs_please.parse_delay = 0;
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
    cron.run("subsplease", op, &parse_query(query))
        .await
        .unwrap()
}

/// Checkpoint в виде эталона: динамические отметки времени замаскированы.
fn state_after(data: &Path) -> Value {
    const NAME: &str = "temp/subsplease_shows.json";
    let raw = match std::fs::read(data.join(NAME)) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut files = Map::new();
            files.insert(NAME.into(), json!("<missing>"));
            return Value::Object(files);
        }
        Err(error) => panic!("read {NAME}: {error}"),
    };
    let mut state: Value = serde_json::from_slice(&raw).unwrap();
    if state["updatedAt"]
        .as_str()
        .is_some_and(|value| !value.is_empty())
    {
        state["updatedAt"] = json!("<now>");
    }
    if let Some(shows) = state.get_mut("shows").and_then(Value::as_object_mut) {
        for entry in shows.values_mut() {
            if entry["lastFetched"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
            {
                entry["lastFetched"] = json!("<now>");
            }
        }
    }
    let mut files = Map::new();
    files.insert(NAME.into(), state);
    Value::Object(files)
}

/// Бакеты базы в виде эталона: адрес сервера и «сейчас» замаскированы, а
/// собранные обходом Go-map поля отсортированы.
fn dump(db: &Arc<Db>, host: &str, start: GoTime) -> Map<String, Value> {
    db.save_changes_to_file_now().unwrap();
    let mut out = Map::new();
    for key in db.master_entries().into_keys() {
        let bucket = db.open_read_no_cache(&key).unwrap();
        let raw = serde_json::to_string(&bucket)
            .unwrap()
            .replace(host, "http://HOST");
        let mut rows: Map<String, Value> = serde_json::from_str(&raw).unwrap();
        for row in rows.values_mut() {
            if row["updateTime"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
            {
                row["updateTime"] = json!("<now>");
            }
            if let Some(created) = row["createTime"]
                .as_str()
                .and_then(gotime::parse_rfc3339_strict)
                && created >= start
            {
                row["createTime"] = json!("<now>");
            }
            for field in ["voices", "languages"] {
                if let Some(values) = row.get_mut(field).and_then(Value::as_array_mut) {
                    values.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
                }
            }
            if let Some(values) = row.get_mut("seasons").and_then(Value::as_array_mut) {
                values.sort_by_key(Value::as_i64);
            }
        }
        out.insert(key, Value::Object(rows));
    }
    out
}

struct Case {
    name: &'static str,
    phase: Phase,
    op: &'static str,
    query: &'static str,
}

fn normalized_body(mut body: Value, host: &str) -> Value {
    if let Some(message) = body.get("error").and_then(Value::as_str) {
        let mut message = message.replace(host, "http://HOST");
        if let Some(at) = message.find("decode latest:") {
            message.truncate(at + "decode latest:".len());
            message.push_str(" <decode error>");
        }
        body["error"] = json!(message);
    }
    body
}

async fn check_case(cron: &Cron, site: &Site, data: &Path, host: &str, want: &Value, case: Case) {
    site.set_phase(case.phase);
    let reply = run(cron, case.op, case.query).await;
    let got_requests = site.take_requests();
    let expected_status = if want[case.name].get("error").is_some() {
        500
    } else {
        200
    };
    assert_eq!(
        reply.status, expected_status,
        "{}: {}",
        case.name, reply.body
    );
    assert_eq!(
        normalized_body(reply.body, host),
        want[case.name],
        "response of {}; requests={got_requests}",
        case.name,
    );
    assert_eq!(
        got_requests, want["requests"][case.name],
        "requests of {}",
        case.name
    );
    assert_eq!(
        state_after(data),
        want["files"][case.name],
        "state after {}",
        case.name
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let want = golden();
    let site = Site::new();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg, db.clone(), &data);
    let start = GoTime::now();

    assert!(cron.has_route("subsplease", "parse"));
    assert!(cron.has_route("subsplease", "parseshows"));
    assert!(!cron.has_route("subsplease", "parselatest"));

    for case in [
        Case {
            name: "parse_default",
            phase: Phase::LatestOld,
            op: "parse",
            query: "",
        },
        Case {
            name: "parse_pages",
            phase: Phase::LatestNew,
            op: "parse",
            query: "pages=3",
        },
        Case {
            name: "parse_max",
            phase: Phase::LatestClamp,
            op: "parse",
            query: "pages=51",
        },
        Case {
            name: "parse_first_http",
            phase: Phase::LatestFirstHttp503,
            op: "parse",
            query: "pages=2",
        },
        Case {
            name: "parse_first_malformed",
            phase: Phase::LatestFirstMalformed,
            op: "parse",
            query: "pages=2",
        },
        Case {
            name: "parse_first_limit",
            phase: Phase::LatestFirstLimitReached,
            op: "parse",
            query: "pages=2",
        },
        Case {
            name: "parse_late_http",
            phase: Phase::LatestLateHttp503,
            op: "parse",
            query: "pages=3",
        },
        Case {
            name: "parse_late_malformed",
            phase: Phase::LatestLateMalformed,
            op: "parse",
            query: "pages=3",
        },
        Case {
            name: "parse_empty_page",
            phase: Phase::LatestEmptyPage,
            op: "parse",
            query: "pages=3",
        },
        Case {
            name: "parse_first_404",
            phase: Phase::LatestFirstHttp404,
            op: "parse",
            query: "pages=2",
        },
        Case {
            name: "parseshows_default",
            phase: Phase::ShowsOld,
            op: "parseshows",
            query: "",
        },
        Case {
            name: "parseshows_continue",
            phase: Phase::ShowsOld,
            op: "parseshows",
            query: "limit=5",
        },
        Case {
            name: "parseshows_reset",
            phase: Phase::ShowsNew,
            op: "parseshows",
            // Whitespace plus mixed case pins TrimSpace + strings.EqualFold.
            query: "limit=5&reset=+TrUe+",
        },
        Case {
            name: "parseshows_schedule_http",
            phase: Phase::ShowsScheduleHttp503,
            op: "parseshows",
            query: "limit=1&reset=true",
        },
        Case {
            name: "parseshows_index_http",
            phase: Phase::ShowsIndexHttp503,
            op: "parseshows",
            query: "limit=1&reset=true",
        },
        Case {
            name: "parseshows_no_sid",
            phase: Phase::ShowsNoSid,
            op: "parseshows",
            query: "limit=1&reset=true",
        },
        Case {
            name: "parseshows_api_http",
            phase: Phase::ShowsApiHttp503,
            op: "parseshows",
            query: "limit=1&reset=true",
        },
        Case {
            name: "parseshows_api_limit",
            phase: Phase::ShowsApiLimitReached,
            op: "parseshows",
            query: "limit=1&reset=true",
        },
        Case {
            name: "parseshows_empty_catalog",
            phase: Phase::ShowsEmptyCatalog,
            op: "parseshows",
            query: "limit=1&reset=true",
        },
    ] {
        check_case(&cron, &site, &data, &host, &want, case).await;
    }
    // Курсор за концом каталога (каталог сократился) — обход с начала.
    std::fs::write(
        data.join("temp/subsplease_shows.json"),
        r#"{"cursor": 9999}"#,
    )
    .unwrap();
    let beyond = Case {
        name: "parseshows_cursor_beyond",
        phase: Phase::ShowsOld,
        op: "parseshows",
        query: "limit=1",
    };
    check_case(&cron, &site, &data, &host, &want, beyond).await;
    let accept = std::mem::take(&mut site.shared.lock().unwrap().accept);
    assert_eq!(json!(accept), want["accept"]);

    let got = dump(&db, &host, start);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(got.len(), expected.len());
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }
}

/// Паузы, как в Go: в `parse` — перед каждой страницей, кроме первой; в
/// `parseshows` — после расписания, после удачной страницы шоу (когда sid
/// ещё не известен) и перед каждым шоу, кроме первого. Эталон идёт без пауз.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    let site = Site::new();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let mut cfg = config(&host);
    cfg.trackers.subs_please.parse_delay = 400;
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg, db, &data);
    cron.ctx().record_pauses(site.pauses.clone());
    let lines = |op: &'static str, query: &'static str| {
        let (cron, site) = (&cron, &site);
        async move {
            let reply = run(cron, op, query).await;
            assert_eq!(reply.status, 200, "{op}?{query}: {}", reply.body);
            site.pauses.take()
        }
    };
    let latest = "/api/?f=latest&tz=UTC";
    site.set_phase(Phase::LatestOld);
    assert_eq!(lines("parse", "pages=1").await, [latest]);
    assert_eq!(
        lines("parse", "pages=2").await,
        [latest, "pause 400", "/api/?f=latest&tz=UTC&p=1"]
    );

    site.set_phase(Phase::ShowsOld);
    let (schedule, index) = ("/api/?f=schedule&tz=UTC", "/shows/");
    assert_eq!(
        lines("parseshows", "limit=1&reset=true").await,
        [
            schedule,
            "pause 400",
            index,
            "/shows/link-click-s3/",
            "pause 400",
            "/api/?f=show&tz=UTC&sid=96",
        ]
    );
    // Шоу 2 отдаёт 503 на странице шоу, шоу 3 обрывает соединение: после
    // неудачной страницы паузы нет, есть только пауза перед следующим шоу. У
    // шоу 4 sid со страницы — снова пауза.
    let mut four = lines("parseshows", "limit=4&reset=true").await;
    // Оборванный запрос клиент может повторить сам; паузы не склеиваются.
    four.dedup_by(|b, a| a == b && !b.starts_with("pause "));
    assert_eq!(
        four,
        [
            schedule,
            "pause 400",
            index,
            "/shows/link-click-s3/",
            "pause 400",
            "/api/?f=show&tz=UTC&sid=96",
            "pause 400",
            "/shows/tensei-shitara-slime-datta-ken-s4/",
            "pause 400",
            "/shows/kore-kaite-shine/",
            "pause 400",
            "/shows/nige-jouzu-no-wakagimi-s2/",
            "pause 400",
            "/api/?f=show&tz=UTC&sid=9001",
        ]
    );
}
