//! kinozal: все четыре операции через [`Cron::run`] против того же
//! поддельного сайта, что и `tools/cron-golden/kinozal.go`. С настоящим
//! Go-парсером сверяются ответы, журнал запросов (авторизация и clearance),
//! форма входа, сохранённая сессия, вложенный файл задач и база. Отдельные
//! прогоны проверяют мёртвую сессию, отказ входа, отсутствие настройки,
//! дневной лимит просмотра magnet и ошибки страниц посреди обхода.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::{Value, json};
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend, decode_cp1251};
use ulov_filedb::Db;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;

#[path = "support/voices.rs"]
mod voices;

const CATEGORIES: [&str; 25] = [
    "45", "46", "8", "6", "15", "17", "35", "39", "13", "14", "24", "11", "9", "47", "18", "37",
    "12", "10", "7", "16", "49", "50", "21", "22", "20",
];

const SYNTHETIC: [&str; 7] = ["8", "45", "46", "49", "22", "21", "20"];

/// `%TODAY_UTC%` — полчаса после местной полуночи Asia/Jerusalem по UTC
/// без смещения: для Go это «сегодня», в зоне трекера — ещё вчера.
fn planted_tasks() -> String {
    PLANTED_TASKS.replace("%TODAY_UTC%", &today_utc())
}

/// Тело `updatetasksparse` эталона с `%TODAY_UTC%` сегодняшнего дня вместо
/// того, с которым эталон снят: задача раздела 45 несёт его как есть.
fn with_todays_task(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap();
    let then = v["tasks"]["45"]["&d=2025&t=1"][0]["updateTime"]
        .as_str()
        .unwrap()
        .to_string();
    body.replace(&then, &today_utc())
}

fn today_utc() -> String {
    let jerusalem = TimeZone::get("Asia/Jerusalem").unwrap();
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(jerusalem.clone())
        .date();
    today
        .at(0, 30, 0, 0)
        .to_zoned_datetime(jerusalem)
        .unwrap()
        .timestamp()
        .to_zoned_datetime(TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

const PLANTED_TASKS: &str = r#"{"45":{"&d=2025&t=1":[{"updateTime":"%TODAY_UTC%","page":0}]},"8":{"&d=2026&t=1":[{"updateTime":"0001-01-01T00:00:00","page":7}]},"6":{"&d=1999&t=1":[{"updateTime":"0001-01-01T00:00:00","page":1}]},"46":{"": [{"updateTime":"0001-01-01T00:00:00","page":9}]}}"#;

const LOGOUT: &str = r#"<div id="user"><a href="/login.php?m=1">Выход</a></div>"#;
const LOGIN_WALL: &str = r#"<html><head><title>Login</title></head><body><form action="/takelogin.php"></form></body></html>"#;
/// Страница без «Кинозал» в CP1251: Go оставляет её сырыми байтами.
const CYRILLIC: &str =
    "<html><head><title>Технические работы</title></head><body>Сайт на обслуживании</body></html>";

const FLARE_COOKIE: &str = "cf_clearance=stubcf; kz_guid=g1";
const FLARE_UA: &str = "Mozilla/5.0 GoldenBrowser";

static CP1251: LazyLock<HashMap<char, u8>> = LazyLock::new(|| {
    let mut m = HashMap::new();
    for b in 0x80u8..=0xff {
        for c in decode_cp1251(&[b]).chars() {
            if c != '\u{FFFD}' {
                m.entry(c).or_insert(b);
            }
        }
    }
    m
});

fn cp1251(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| {
            if (c as u32) < 0x80 {
                c as u8
            } else {
                CP1251.get(&c).copied().unwrap_or(b'?')
            }
        })
        .collect()
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/kinozal")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/kinozal.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local kinozal must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Default)]
struct SiteState {
    logins: i64,
    pages: i64,
    details: i64,
    issued: usize,
    sessions: HashSet<String>,
    error_mode: &'static str,
    quota_mode: bool,
    retitle: bool,
    /// На этом по счёту запросе `browse.php` сайт забывает все сессии.
    forget_at: i64,
    last_login: Value,
    log: Vec<String>,
}

impl SiteState {
    fn note(&mut self, method: &Method, uri: &Uri, auth: &str, flare: bool, status: u16) {
        let uri = uri.path_and_query().map_or("", |p| p.as_str());
        self.log.push(format!(
            "{method} {uri} auth={auth} flare={flare} -> {status}"
        ));
    }
}

type Shared = Arc<Mutex<SiteState>>;

struct Site {
    state: Shared,
    browse46: String,
    synthetic: String,
}

fn session_key(uid: &str, pass: &str) -> String {
    format!("{uid}\0{pass}")
}

fn cookie(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .find_map(|(n, v)| (n == name).then(|| v.to_string()))
        .unwrap_or_default()
}

fn request_auth(s: &SiteState, headers: &HeaderMap) -> &'static str {
    let uid = cookie(headers, "uid");
    let pass = cookie(headers, "pass");
    if !uid.is_empty() && !pass.is_empty() && s.sessions.contains(&session_key(&uid, &pass)) {
        "live"
    } else if !uid.is_empty() || !pass.is_empty() {
        "dead"
    } else {
        "none"
    }
}

fn synthetic_rows(all: &str, cat: &str) -> String {
    let start = format!("<!-- cat:{cat} -->");
    let end = format!("<!-- /cat:{cat} -->");
    let Some((_, rest)) = all.split_once(&start) else {
        return String::new();
    };
    rest.split_once(&end)
        .map_or_else(String::new, |(rows, _)| rows.trim().to_string())
}

fn pager_html(cat: &str, max_page: i64) -> String {
    (max_page > 0).then_some(max_page).map_or_else(String::new, |last| {
        format!(
            r#"<ul><li><a href="?c={cat}&amp;page={last}">{}</a></li><li><a rel="next" href="?c={cat}&amp;page=1">Вперед</a></li></ul>"#,
            last + 1
        )
    })
}

fn row(id: &str, title: &str) -> String {
    format!(
        r#"<tr class=bg><td><a href="/details.php?id={id}" class="r1">{title}</a></td><td class='s'>1.00 ГБ</td><td class='sl_s'>7</td><td class='sl_p'>1</td><td class='s'>18.12.2026 в 10:20</td></tr>"#
    )
}

fn quota_rows() -> String {
    [
        ("4501", "Успешный / Success / 2024"),
        ("4590", "Без хеша / No Hash / 2023"),
        ("4591", "Лимит / Quota / 2022"),
        ("4592", "После лимита / After Quota / 2021"),
    ]
    .into_iter()
    .map(|(id, title)| row(id, title))
    .collect::<Vec<_>>()
    .join("\n")
}

/// Бакет второй строки не читается (на его месте каталог).
fn broken_rows() -> String {
    row("4510", "Перед / Before / 2020") + &row("4511", "Сломанный / Broken / 2020")
}

fn listing(cat: &str, rows: &str, max_page: i64) -> String {
    format!(
        r#"<!DOCTYPE HTML><html lang="ru"><head><meta charset="windows-1251"><title>Раздачи :: Кинозал.GURU</title></head><body>{LOGOUT}<table class="t_peer w100p"><tbody>{rows}</tbody></table>{}</body></html>"#,
        pager_html(cat, max_page)
    )
}

fn html_cp1251(status: StatusCode, body: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=windows-1251")],
        cp1251(body),
    )
        .into_response()
}

fn html_utf8(status: StatusCode, body: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=UTF-8")],
        body.to_string(),
    )
        .into_response()
}

/// Тот же сайт, что у `kinozalSite` генератора эталона.
async fn serve_site(state: Shared) -> String {
    async fn handle(
        State(site): State<Arc<Site>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let mut s = site.state.lock().unwrap();
        let q = parse_query(uri.query().unwrap_or(""));
        let auth = request_auth(&s, &headers);
        let flare = !cookie(&headers, "cf_clearance").is_empty();
        let get = |h: header::HeaderName| {
            headers
                .get(h)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };

        match uri.path() {
            "/takelogin.php" => {
                s.logins += 1;
                s.last_login = json!({
                    "method": method.as_str(),
                    "path": uri.path_and_query().map_or("", |p| p.as_str()),
                    "body": String::from_utf8_lossy(&body),
                    "cookie": get(header::COOKIE),
                    "userAgent": get(header::USER_AGENT),
                    "referer": get(header::REFERER),
                    "origin": get(header::ORIGIN),
                    "contentType": get(header::CONTENT_TYPE),
                });
                let form = parse_query(&String::from_utf8_lossy(&body));
                let good = form.first("username") == Some(b"stub-user".as_slice())
                    && form.first("password") == Some(b"stub pass&=".as_slice())
                    && form.first("returnto") == Some(b"".as_slice());
                if method != Method::POST || !good {
                    s.note(&method, &uri, auth, flare, 200);
                    return html_cp1251(StatusCode::OK, LOGIN_WALL);
                }
                s.issued += 1;
                // uid на сайте числовой: Go берёт его шаблоном `uid=([0-9]+)`.
                let uid = format!("{}", 1000 + s.issued);
                let pass = format!("p{}", s.issued);
                s.sessions.insert(session_key(&uid, &pass));
                let mut h = HeaderMap::new();
                h.append(
                    header::SET_COOKIE,
                    format!("uid={uid}; path=/; HttpOnly").parse().unwrap(),
                );
                h.append(
                    header::SET_COOKIE,
                    format!("pass={pass}; path=/; HttpOnly").parse().unwrap(),
                );
                h.insert(header::LOCATION, "/browse.php?c=45&page=0".parse().unwrap());
                s.note(&method, &uri, auth, flare, 302);
                (StatusCode::FOUND, h).into_response()
            }
            "/get_srv_details.php" => {
                s.details += 1;
                if auth != "live" {
                    s.note(&method, &uri, auth, flare, 403);
                    return html_utf8(StatusCode::FORBIDDEN, "not authorized");
                }
                let id = q.get("id");
                let text = if id.ends_with("90") {
                    "Раздача удалена".to_string()
                } else if s.quota_mode && id.ends_with("91") {
                    "Увы, вы Зритель. Вам доступно к просмотру всего 100 раздач в сутки".to_string()
                } else {
                    let n = id.parse::<u64>().unwrap_or_default();
                    format!("<ul><li>Инфо хеш: {n:040x}</li></ul>")
                };
                s.note(&method, &uri, auth, flare, 200);
                html_utf8(StatusCode::OK, &text)
            }
            "/browse.php" => {
                s.pages += 1;
                if s.forget_at > 0 && s.pages == s.forget_at {
                    s.sessions.clear();
                }
                let auth = request_auth(&s, &headers);
                if auth != "live" {
                    s.note(&method, &uri, auth, flare, 200);
                    return html_cp1251(StatusCode::OK, LOGIN_WALL);
                }
                let cat = q.get("c");
                let page = q.get("page").parse::<i64>().unwrap_or_default();
                if !CATEGORIES.contains(&cat.as_str()) {
                    s.note(&method, &uri, auth, flare, 404);
                    return StatusCode::NOT_FOUND.into_response();
                }
                let arg = if q.get("d").is_empty() && q.get("t").is_empty() {
                    String::new()
                } else {
                    format!("&d={}&t={}", q.get("d"), q.get("t"))
                };
                if cat == "46" && page == 0 && arg.is_empty() {
                    match s.error_mode {
                        "status500" => {
                            s.note(&method, &uri, auth, flare, 500);
                            return html_cp1251(StatusCode::INTERNAL_SERVER_ERROR, "boom");
                        }
                        "empty" => {
                            s.note(&method, &uri, auth, flare, 200);
                            return StatusCode::OK.into_response();
                        }
                        "wall" => {
                            s.note(&method, &uri, auth, flare, 200);
                            return html_cp1251(StatusCode::OK, LOGIN_WALL);
                        }
                        "noBrand" => {
                            s.note(&method, &uri, auth, flare, 200);
                            return html_cp1251(
                                StatusCode::OK,
                                "<html><head><title>Maintenance</title></head><body>maintenance</body></html>",
                            );
                        }
                        "cyrillic" => {
                            s.note(&method, &uri, auth, flare, 200);
                            return html_cp1251(StatusCode::OK, CYRILLIC);
                        }
                        "noLogout" => {
                            s.note(&method, &uri, auth, flare, 200);
                            let rows = synthetic_rows(&site.synthetic, &cat);
                            let body = listing(&cat, &rows, 0).replacen(LOGOUT, "", 1);
                            return html_cp1251(StatusCode::OK, &body);
                        }
                        _ => {}
                    }
                }
                if !arg.is_empty() {
                    let max_page = match (cat.as_str(), arg.as_str()) {
                        ("6", "&d=1999&t=1") => {
                            s.note(&method, &uri, auth, flare, 500);
                            return html_cp1251(StatusCode::INTERNAL_SERVER_ERROR, "boom");
                        }
                        ("8", "&d=2026&t=1") => 2,
                        ("45", "&d=2025&t=1") => {
                            s.note(&method, &uri, auth, flare, 200);
                            return html_cp1251(StatusCode::OK, &listing(&cat, "", 0));
                        }
                        _ if s.error_mode == "wallAll" => {
                            s.note(&method, &uri, auth, flare, 200);
                            return html_cp1251(StatusCode::OK, LOGIN_WALL);
                        }
                        ("45", "&d=2026&t=1") => 1,
                        _ => {
                            s.note(&method, &uri, auth, flare, 200);
                            return StatusCode::OK.into_response();
                        }
                    };
                    let mut rows = if page == 0 {
                        synthetic_rows(&site.synthetic, &cat)
                    } else {
                        String::new()
                    };
                    rows = rows.replace("%RETITLE%", if s.retitle { " Обновлено" } else { "" });
                    let body = listing(&cat, &rows, max_page);
                    s.note(&method, &uri, auth, flare, 200);
                    return html_cp1251(StatusCode::OK, &body);
                }

                let mut rows = String::new();
                if s.quota_mode && cat == "45" && page == 0 {
                    rows = quota_rows();
                } else if s.quota_mode {
                    // Короткий quota-сценарий: остальные разделы пусты, но
                    // остаются настоящими авторизованными списками.
                } else if s.error_mode == "broken" && cat == "45" && page == 0 {
                    rows = broken_rows();
                } else if s.error_mode == "broken" {
                } else if cat == "46" && page == 0 {
                    s.note(&method, &uri, auth, flare, 200);
                    return html_cp1251(StatusCode::OK, &site.browse46);
                } else if (cat == "46" && page == 1)
                    || (page == 0 && SYNTHETIC.contains(&cat.as_str()))
                {
                    rows = synthetic_rows(&site.synthetic, &cat);
                }
                rows = rows.replace("%RETITLE%", if s.retitle { " Обновлено" } else { "" });
                let body = listing(&cat, &rows, 0);
                s.note(&method, &uri, auth, flare, 200);
                html_cp1251(StatusCode::OK, &body)
            }
            _ => {
                s.note(&method, &uri, auth, flare, 404);
                StatusCode::NOT_FOUND.into_response()
            }
        }
    }

    let site = Site {
        state,
        browse46: fixture("browse_cat46.html"),
        synthetic: fixture("synthetic_rows.html"),
    };
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(Arc::new(site));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str, user: &str, password: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let t = &mut cfg.trackers.kinozal;
    t.host = host.into();
    t.alias = String::new();
    t.fetch_mode = String::new();
    t.cookie = String::new();
    t.login.u = user.into();
    t.login.p = password.into();
    t.parse_delay = 0;
    cfg
}

fn seed_flare(data: &Path) {
    let dir = data.join("cookie");
    std::fs::create_dir_all(&dir).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let body = json!({
        "domain": "127.0.0.1",
        "flare_cookie": FLARE_COOKIE,
        "flare_user_agent": FLARE_UA,
        "flare_obtained": now,
    });
    std::fs::write(dir.join("127.0.0.1.json"), body.to_string()).unwrap();
}

fn setup(
    cfg: ulov_config::Config,
    db: Arc<Db>,
    data: &Path,
    saved: &str,
) -> (Arc<Cron>, Arc<Fetcher>) {
    seed_flare(data);
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    if !saved.is_empty() {
        fetcher.sessions().save_auth("127.0.0.1", saved);
    }
    let cron = Cron::new(cfg, db, fetcher.clone(), data);
    cron.ctx().set_local_zone(golden_zone());
    cron.ctx().skip_fixed_pauses();
    (cron, fetcher)
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    (dir, path)
}

async fn run(cron: &Cron, op: &str, query: &str) -> ulov_cron::Reply {
    cron.run("kinozal", op, &parse_query(query)).await.unwrap()
}

fn take(state: &Shared, sort_log: bool) -> Value {
    let mut s = state.lock().unwrap();
    let mut log = std::mem::take(&mut s.log);
    if sort_log {
        log.sort_unstable();
    }
    // Пустой журнал у Go — nil-срез, в JSON — null.
    let log = if log.is_empty() {
        Value::Null
    } else {
        json!(log)
    };
    let v = json!({
        "logins": s.logins,
        "pages": s.pages,
        "details": s.details,
        "log": log,
    });
    (s.logins, s.pages, s.details) = (0, 0, 0);
    v
}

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
            // `dumpBuckets`: не раньше старта — «<now>», в первый час суток
            // до старта — «<yesterday>» («вчера» — ровно сутки назад).
            if let Some(t) = row["createTime"]
                .as_str()
                .and_then(gotime::parse_rfc3339_strict)
            {
                const HOUR: i128 = 3_600_000_000_000;
                let day = start.unix_nanos() - 24 * HOUR;
                if t >= start {
                    row["createTime"] = json!("<now>");
                } else if (day..day + HOUR).contains(&t.unix_nanos()) {
                    row["createTime"] = json!("<yesterday>");
                }
            }
            for k in ["voices", "languages", "seasons"] {
                if let Some(arr) = row.get_mut(k).and_then(Value::as_array_mut) {
                    arr.sort_by_key(|v| v.to_string());
                }
            }
        }
        out.insert(key, Value::Object(rows));
    }
    out
}

fn tasks_after(data: &Path) -> Value {
    let raw = std::fs::read_to_string(data.join("temp/kinozal_taskParse.json")).unwrap();
    // `json.Marshal` экранирует `&` в ключах `&d=2026&t=1`.
    assert!(raw.contains("\\u0026d=") && !raw.contains('&'), "{raw}");
    let mut tasks: Value = serde_json::from_str(&raw).unwrap();
    for by_arg in tasks.as_object_mut().unwrap().values_mut() {
        for list in by_arg.as_object_mut().unwrap().values_mut() {
            for t in list.as_array_mut().unwrap() {
                if t["updateTime"] != "0001-01-01T00:00:00" {
                    t["updateTime"] = json!("<today>");
                }
                if t.get("parseAllCycleId").is_some() {
                    t["parseAllCycleId"] = json!("<cycle>");
                }
            }
        }
    }
    tasks
}

fn with_host(v: &Value, host: &str) -> Value {
    serde_json::from_str(&v.to_string().replace(host, "http://HOST")).unwrap()
}

static DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"for [0-9]+(?:\.[0-9]+)?(?:h|m|s|ms|µs|ns)(?:[0-9]+(?:\.[0-9]+)?(?:h|m|s|ms|µs|ns))*",
    )
    .unwrap()
});

fn mask(s: &str) -> String {
    DURATION.replace_all(s, "for <d>").into_owned()
}

fn expected_parse(result: &Value) -> Value {
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        // Статус генератор считает как `cronErrorStatus` сервера.
        return json!({"error": error, "status": result["status"]});
    }
    let mut expected = result.clone();
    expected["text"] = json!(format!(
        "fetched={} +{} ~{} ={} failed={}",
        result["fetched"], result["added"], result["updated"], result["skipped"], result["failed"]
    ));
    expected
}

fn masked_reply(mut body: Value) -> Value {
    if let Some(error) = body.get_mut("error")
        && let Some(s) = error.as_str()
    {
        *error = json!(mask(s));
    }
    body
}

fn expected_text(result: &Value) -> Value {
    json!({"status": "ok", "text": result["text"]})
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("kinozal", &mut want);
    let state: Shared = Arc::new(Mutex::new(SiteState {
        sessions: HashSet::from([session_key("stub", "stub")]),
        ..SiteState::default()
    }));
    let host = serve_site(state.clone()).await;

    let (_dir, data) = tmp();
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::write(data.join("temp/kinozal_taskParse.json"), planted_tasks()).unwrap();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let (cron, fetcher) = setup(cfg.clone(), db.clone(), &data, "");
    let start = GoTime::now();
    let ops = &want["ops"];
    assert!(cron.has_route("kinozal", "parsealltask"));

    for (name, query) in [("first", ""), ("second", ""), ("pageOne", "page=1")] {
        let reply = run(&cron, "parse", query).await;
        assert_eq!(reply.status, 200, "{name}: {}", reply.body);
        assert_eq!(reply.body, expected_parse(&ops[name]["result"]), "{name}");
        assert_eq!(
            take(&state, false),
            ops[name]["requests"],
            "requests of {name}"
        );
        if name == "first" {
            let login = state.lock().unwrap().last_login.clone();
            assert_eq!(with_host(&login, &host), want["login"], "login form");
            state.lock().unwrap().retitle = true;
        }
    }

    let reply = run(&cron, "updatetasksparse", "").await;
    assert_eq!(
        reply.raw,
        ops["updatetasksparse"]["body"]
            .as_str()
            .map(with_todays_task)
    );
    assert_eq!(take(&state, false), ops["updatetasksparse"]["requests"]);

    for name in ["parselatestFirst", "parselatestSecond"] {
        let reply = run(&cron, "parselatest", "pages=2").await;
        assert_eq!(reply.status, 200, "{name}: {}", reply.body);
        assert_eq!(reply.body, expected_text(&ops[name]["result"]), "{name}");
        assert_eq!(
            take(&state, false),
            ops[name]["requests"],
            "requests of {name}"
        );
    }

    for (name, query) in [("parsealltask", ""), ("parsealltaskForce", "force=true")] {
        let reply = run(&cron, "parsealltask", query).await;
        assert_eq!(reply.status, 200, "{name}: {}", reply.body);
        assert_eq!(reply.body, expected_text(&ops[name]["result"]), "{name}");
        assert_eq!(
            take(&state, true),
            ops[name]["requests"],
            "requests of {name}"
        );
    }

    let saved = fetcher.sessions().load_auth("127.0.0.1").0;
    assert_eq!(saved, want["savedAuth"].as_str().unwrap());

    // Новый Cron читает записанную сессию и не входит снова. `setup` заново
    // кладёт сессию браузера и затирает файл, поэтому сохранённая кука
    // передаётся ему явно: в Go хранилище сессий одно на процесс.
    let (stored_cron, _) = setup(cfg.clone(), db.clone(), &data, &saved);
    let reply = run(&stored_cron, "parse", "page=99").await;
    assert_eq!(reply.status, 200, "stored: {}", reply.body);
    assert_eq!(reply.body, expected_parse(&want["stored"]["result"]));
    assert_eq!(take(&state, false), want["stored"]["requests"]);

    assert_eq!(tasks_after(&data), want["tasks"]);
    let got = dump(&db, &host, start);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }

    // Дополнительные прогоны используют ту же базу, но отдельные Data и
    // Fetcher: так же устроен Go-эталон.
    {
        let (_run_dir, run_data) = tmp();
        state.lock().unwrap().retitle = false;
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, "uid=dead; pass=dead;");
        let reply = run(&c, "parse", "").await;
        assert_eq!(reply.body, expected_parse(&want["dead"]["result"]));
        assert_eq!(take(&state, false), want["dead"]["requests"]);
    }

    {
        let (_run_dir, run_data) = tmp();
        let bad_cfg = config(&host, "stub-user", "wrong");
        let (c, _) = setup(bad_cfg, db.clone(), &run_data, "");
        for name in ["first", "second"] {
            let reply = run(&c, "parse", "").await;
            assert_eq!(
                masked_reply(reply.body),
                expected_parse(&want["reject"][name]),
                "reject {name}"
            );
        }
        for (op, name, query) in [
            ("parsealltask", "parsealltask", ""),
            ("parselatest", "parselatest", "pages=1"),
        ] {
            let reply = run(&c, op, query).await;
            assert_eq!(reply.status, 500, "reject {op}");
            assert_eq!(reply.body["status"], "work_login", "reject {op}");
            assert_eq!(
                mask(reply.body["error"].as_str().unwrap()),
                want["reject"][name].as_str().unwrap(),
                "reject {op}"
            );
        }
        assert_eq!(take(&state, false), want["reject"]["requests"]);
    }

    {
        let (_run_dir, run_data) = tmp();
        let (c, _) = setup(config(&host, "", ""), db.clone(), &run_data, "");
        let reply = run(&c, "parse", "").await;
        assert_eq!(
            masked_reply(reply.body),
            expected_parse(&want["unconfigured"]["parse"])
        );
        let reply = run(&c, "updatetasksparse", "").await;
        assert_eq!(reply.status, 500);
        assert_eq!(reply.body["status"], "work_login");
        assert_eq!(
            mask(reply.body["error"].as_str().unwrap()),
            want["unconfigured"]["updatetasksparse"].as_str().unwrap()
        );
        assert_eq!(take(&state, false), want["unconfigured"]["requests"]);
    }

    {
        let (_run_dir, run_data) = tmp();
        {
            let mut s = state.lock().unwrap();
            s.quota_mode = true;
            s.error_mode = "";
        }
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, "uid=stub; pass=stub;");
        for name in ["first", "second"] {
            let reply = run(&c, "parse", "").await;
            assert_eq!(reply.status, 200, "quota {name}: {}", reply.body);
            assert_eq!(
                reply.body,
                expected_parse(&want["quota"][name]["result"]),
                "quota {name}"
            );
            assert_eq!(
                take(&state, false),
                want["quota"][name]["requests"],
                "quota requests {name}"
            );
        }
    }

    for mode in ["status500", "empty", "wall", "noBrand", "cyrillic"] {
        let (_run_dir, run_data) = tmp();
        {
            let mut s = state.lock().unwrap();
            s.quota_mode = false;
            s.error_mode = mode;
        }
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, "uid=stub; pass=stub;");
        let reply = run(&c, "parse", "").await;
        assert_eq!(reply.status, 500, "{mode}: {}", reply.body);
        assert_eq!(
            masked_reply(reply.body),
            expected_parse(&want["errors"][mode]["result"]),
            "error mode {mode}"
        );
        assert_eq!(
            take(&state, false),
            want["errors"][mode]["requests"],
            "requests of error mode {mode}"
        );
        // parselatest на той же странице: ошибка считается, обход идёт дальше.
        let reply = run(&c, "parselatest", "pages=1").await;
        assert_eq!(
            reply.body,
            expected_text(&want["errors"][mode]["parselatest"]),
            "parselatest in error mode {mode}"
        );
        assert_eq!(
            take(&state, false),
            want["errors"][mode]["parselatestRequests"],
            "parselatest requests of error mode {mode}"
        );
    }

    // Список без «Выход» (раздел 46): строки разбираются, сессия освежается входом.
    // Мёртвая кука и форма входа на разделе 46: вход посреди обхода упирается в
    // паузу, и Go её ошибкой не считает.
    for (name, mode, saved) in [
        ("noLogout", "noLogout", "uid=stub; pass=stub;"),
        ("deadWall", "wall", "uid=dead; pass=dead;"),
    ] {
        let (_run_dir, run_data) = tmp();
        state.lock().unwrap().error_mode = mode;
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, saved);
        let reply = run(&c, "parse", "").await;
        assert_eq!(
            masked_reply(reply.body),
            expected_parse(&want[name]["result"]),
            "{name}"
        );
        assert_eq!(
            take(&state, false),
            want[name]["requests"],
            "requests of {name}"
        );
    }

    // parsealltask, у которого годовые страницы — форма входа: после входа
    // снова форма, и обход останавливается.
    {
        let (_run_dir, run_data) = tmp();
        std::fs::create_dir_all(run_data.join("temp")).unwrap();
        std::fs::write(
            run_data.join("temp/kinozal_taskParse.json"),
            r#"{"45":{"&d=2026&t=1":[{"updateTime":"0001-01-01T00:00:00","page":0},{"updateTime":"0001-01-01T00:00:00","page":1}]}}"#,
        )
        .unwrap();
        state.lock().unwrap().error_mode = "wallAll";
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, "uid=stub; pass=stub;");
        let reply = run(&c, "parsealltask", "").await;
        assert_eq!(reply.status, 500, "wallAll: {}", reply.body);
        assert_eq!(reply.body["status"], "work_login");
        assert_eq!(
            mask(reply.body["error"].as_str().unwrap()),
            want["wallAll"]["parsealltask"].as_str().unwrap()
        );
        assert_eq!(take(&state, false), want["wallAll"]["requests"]);
    }

    // Правки базы: у «Двойник» 8015 пропал magnet (запрашивается снова), у
    // 8014 лишний тип — запись без изменений меняется на месте, когда бакет
    // пишется из-за соседней.
    {
        let key = ulov_filedb::name_to_hash("Двойник", "Double");
        let mut b = db.open_read(&key).unwrap();
        for (id, field, value) in [
            ("8015", "magnet", json!(" ")),
            ("8014", "types", json!(["movie", "extra"])),
        ] {
            let url = format!("{host}/details.php?id={id}");
            let mut row = b[&url].as_deref().unwrap().clone();
            row.insert(field.into(), value);
            b.insert(url, Some(row.into()));
        }
        db.save_bucket(&key, b, GoTime::now());
        let (_run_dir, run_data) = tmp();
        state.lock().unwrap().error_mode = "";
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, "uid=stub; pass=stub;");
        let reply = run(&c, "parse", "").await;
        assert_eq!(reply.body, expected_parse(&want["lostMagnet"]["result"]));
        assert_eq!(take(&state, false), want["lostMagnet"]["requests"]);
    }

    // Сохранённая живая сессия, которую сайт забывает на третьем запросе
    // browse.php (раздел 46): вход посреди обхода и повтор страницы.
    {
        let (_run_dir, run_data) = tmp();
        {
            let mut s = state.lock().unwrap();
            s.error_mode = "";
            s.sessions.insert(session_key("2000", "q"));
            s.forget_at = 3;
        }
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, "uid=2000; pass=q;");
        let reply = run(&c, "parse", "").await;
        assert_eq!(reply.status, 200, "forgotten: {}", reply.body);
        assert_eq!(reply.body, expected_parse(&want["forgotten"]["result"]));
        assert_eq!(take(&state, false), want["forgotten"]["requests"]);
        let mut s = state.lock().unwrap();
        s.forget_at = 0;
        s.sessions.insert(session_key("stub", "stub"));
    }

    // Кука из конфига без логина, запросы через alias, адреса записей — от host.
    {
        let (_run_dir, run_data) = tmp();
        let mut cookie_cfg = config("http://kinozal.test/", "", "");
        cookie_cfg.trackers.kinozal.alias = format!(" {host}/ ");
        cookie_cfg.trackers.kinozal.cookie = " uid=stub; pass=stub; ".into();
        let (c, _) = setup(cookie_cfg, db.clone(), &run_data, "");
        let reply = run(&c, "parse", "").await;
        assert_eq!(reply.status, 200, "configCookie: {}", reply.body);
        assert_eq!(reply.body, expected_parse(&want["configCookie"]["result"]));
        assert_eq!(take(&state, false), want["configCookie"]["requests"]);
    }

    {
        let (_run_dir, run_data) = tmp();
        let mut disabled_cfg = cfg.clone();
        disabled_cfg.disable_trackers = vec!["kinozal".into()];
        let (c, _) = setup(disabled_cfg, db.clone(), &run_data, "");
        let reply = run(&c, "parse", "").await;
        assert_eq!(reply.body, expected_parse(&want["disabled"]["result"]));
        assert_eq!(take(&state, false), want["disabled"]["requests"]);
    }

    // Бакет «Сломанный» не читается (в разделе 45 оригинала нет): parse —
    // ошибка, и запись «Перед» тоже не пишется; parselatest — ошибка записи
    // страницы, обход идёт дальше.
    {
        let path = db.path_db(&ulov_filedb::name_to_hash("Сломанный", ""));
        std::fs::create_dir_all(&path).unwrap();
        let rel = path
            .strip_prefix(&data)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(rel, want["broken"]["path"].as_str().unwrap());
        let (_run_dir, run_data) = tmp();
        state.lock().unwrap().error_mode = "broken";
        let (c, _) = setup(cfg.clone(), db.clone(), &run_data, "uid=stub; pass=stub;");
        let reply = run(&c, "parse", "").await;
        let golden = &want["broken"]["result"];
        assert_eq!(reply.status, 500, "broken: {}", reply.body);
        assert_eq!(reply.body["status"], golden["status"]);
        // Текст ошибки чтения — от своего filedb; путь бакета тот же.
        assert!(golden["error"].as_str().unwrap().contains(&rel));
        assert!(
            reply.body["error"].as_str().unwrap().contains(&rel),
            "{}",
            reply.body
        );
        assert_eq!(take(&state, false), want["broken"]["requests"]);
        let reply = run(&c, "parselatest", "pages=1").await;
        assert_eq!(reply.body, expected_text(&want["broken"]["parselatest"]));
        assert_eq!(take(&state, false), want["broken"]["parselatestRequests"]);
    }

    let got = dump(&db, &host, start);
    let expected = want["bucketsEnd"].as_object().unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(rows), "bucket at the end {key}");
    }
}
