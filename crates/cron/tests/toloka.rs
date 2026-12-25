//! toloka против Go-парсера: тот же поддельный сайт, что у
//! `tools/cron-golden/toloka.go`, ответы операций, журнал запросов с sid,
//! форма входа, сохранённая сессия, файл задач и база сверяются с
//! `tests/golden/toloka.json`. Каталог закрыт, phpBB меняет `toloka_sid` на
//! каждом ответе: парсер, который не переносит `Set-Cookie`, споткнётся уже
//! на второй странице.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::{Value, json};
use ulov_cron::{Cron, CronError, ParseResult, toloka};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend, cookie_names};
use ulov_filedb::Db;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;

/// Раздел → замена `@` в синтетических строках.
const SYNTHETIC: [(&str, &str); 5] = [
    ("16", "1"),
    ("32", "2"),
    ("127", "3"),
    ("140", "4"),
    ("12", "5"),
];

fn pager(cat: &str) -> Option<i64> {
    match cat {
        "16" => Some(3),
        "32" => Some(1),
        "12" => Some(2),
        "131" => Some(4),
        _ => None,
    }
}

fn small(cat: &str) -> &'static [(&'static str, &'static str)] {
    match cat {
        "96" => &[
            ("9601", "Дюна / Dune (2021) BDRip 1080p"),
            ("9602", "Оппенгеймер / Oppenheimer (2023) WEB-DL"),
        ],
        "173" => &[
            (
                "17301",
                "Відьмак (Сезон 2) / The Witcher (Season 2) (2021) WEB-DL",
            ),
            ("17302", "Слуга народу (Сезон 3) (2019) WEB-DL"),
        ],
        _ => &[],
    }
}

const MAINTENANCE_CAT: &str = "174";
const WALL_CAT: &str = "227";
const EMPTY_BODY_CAT: &str = "226";
const BROKEN_CAT: &str = "230";
const NOT_FOUND_CAT: &str = "131";
const RATE_LIMITED_CAT: &str = "173";

const PLANTED_TASKS: &str = r#"{"16":[{"updateTime":"0001-01-01T00:00:00","page":7}],"226":[{"updateTime":"0001-01-01T00:00:00","page":0}],"230":[{"updateTime":"0001-01-01T00:00:00","page":1}]}"#;

const FLARE_COOKIE: &str = "cf_clearance=stubcf";
const FLARE_UA: &str = "Mozilla/5.0 GoldenBrowser";
const USER_DATA: &str = "a%3A2%3A%7Bs%3A11%3A%22autologinid%22%3Bs%3A0%3A%22%22%3Bs%3A6%3A%22userid%22%3Bi%3A444179%3B%7D";
const GUEST_DATA: &str =
    "a%3A2%3A%7Bs%3A11%3A%22autologinid%22%3Bs%3A0%3A%22%22%3Bs%3A6%3A%22userid%22%3Bi%3A-1%3B%7D";
const LAST_VISIT: &str = "toloka___lastvisit=; expires=Thu, 01-Jan-1970 00:00:01 GMT; path=/";

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/toloka")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/toloka.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local toloka must not need the browser");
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
    downloads: i64,
    login_pages: i64,
    issued: usize,
    /// sid → сессия.
    owner: HashMap<String, String>,
    /// Сессия → последний выданный ей sid.
    current: HashMap<String, String>,
    login_mode: &'static str,
    refuse_all: bool,
    retitle: bool,
    hits: HashMap<String, i64>,
    last_login: Value,
    log: Vec<String>,
}

impl SiteState {
    fn note(&mut self, method: &Method, uri: &Uri, sid: &str, status: u16, issued: &str) {
        let uri = uri.path_and_query().map_or("", |p| p.as_str());
        self.log
            .push(format!("{method} {uri} sid={sid} -> {status} {issued}"));
    }

    /// Новый sid сессии (`rotate` генератора).
    fn rotate(&mut self, h: &mut HeaderMap, session: &str) -> String {
        self.issued += 1;
        let sid = format!("s{}", self.issued);
        self.owner.insert(sid.clone(), session.into());
        self.current.insert(session.into(), sid.clone());
        add_cookie(h, &format!("toloka_sid={sid}; path=/; secure; HttpOnly"));
        add_cookie(h, LAST_VISIT);
        sid
    }

    fn guest(&mut self, h: &mut HeaderMap, data: bool) -> String {
        self.issued += 1;
        let sid = format!("g{}", self.issued);
        add_cookie(h, &format!("toloka_sid={sid}; path=/; secure; HttpOnly"));
        if data {
            add_cookie(
                h,
                &format!("toloka_data={GUEST_DATA}; expires=Sat, 19-Dec-2027 10:00:00 GMT; path=/"),
            );
        }
        sid
    }
}

type Shared = Arc<Mutex<SiteState>>;

struct Site {
    state: Shared,
    login_form: String,
    synthetic: String,
}

fn add_cookie(h: &mut HeaderMap, v: &str) {
    h.append(header::SET_COOKIE, v.parse().unwrap());
}

fn row(id: &str, title: &str, size: &str, date: &str) -> String {
    format!(
        r#"<tr><td class="row1"><a href="t{id}" class="topictitle">{title}</a></td><td class="row2"><a href="download.php?id={id}" class="genmed" rel="nofollow">{size}</a></td><td class="row2"><span class="seedmed" title="Сідів"><b>7</b></span></td><td class="row2"><span class="leechmed" title="Лічерів"><b>1</b></span></td><td class="row3"><span class="postdetails">{date}</span></td></tr>"#
    )
}

fn pager_html(cat: &str) -> String {
    pager(cat).map_or_else(String::new, |n| {
        format!(
            r#"<span class="nav">Сторінка <b>1</b> з <b>{n}</b>&nbsp;&nbsp;<a href="f{cat}-45?sort=8">2</a>, <a href="f{cat}-{}?sort=8">{n}</a>&nbsp;&nbsp;<a href="f{cat}-45?sort=8">наступна</a></span>"#,
            (n - 1) * 45
        )
    })
}

fn listing(cat: &str, rows: &str) -> String {
    // Строка раздачи без </tr> — в куске до первого </tr>, который Go не
    // разбирает.
    let decoy = row(
        "99901",
        "Оголошення / Notice (2026)",
        "1&nbsp;GB",
        "2026-12-18 10:00",
    );
    let decoy = decoy.strip_suffix("</tr>").unwrap();
    format!(
        "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\">\n<html lang=\"uk\" dir=\"ltr\">\n<head><title>Толока</title></head>\n<body>\n<table class=\"forumline\">{decoy}<tr><th>Тема</th><th>Розмір</th><th>S</th><th>L</th><th>Додано</th></tr>\n{rows}</table>\n{}\n</body></html>",
        pager_html(cat)
    )
}

/// `.torrent` раздачи: хэш info зависит от номера, трекер — с ключом.
fn torrent(id: &str) -> Vec<u8> {
    let ann = "http://bt.toloka.to/ann?uk=PASSKEY01";
    let name = format!("toloka-{id}");
    format!(
        "d8:announce{}:{ann}4:infod6:lengthi{id}e4:name{}:{name}ee",
        ann.len(),
        name.len()
    )
    .into_bytes()
}

fn html(status: StatusCode, h: HeaderMap, body: &str) -> Response {
    let mut h = h;
    h.insert(
        header::CONTENT_TYPE,
        "text/html; charset=UTF-8".parse().unwrap(),
    );
    (status, h, body.to_string()).into_response()
}

fn redirect(h: HeaderMap, to: &str) -> Response {
    let mut h = h;
    h.insert(header::LOCATION, to.parse().unwrap());
    (StatusCode::FOUND, h).into_response()
}

/// Тот же сайт, что у `tolokaSite` в tools/cron-golden/toloka.go.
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
        let get = |h: header::HeaderName| {
            headers
                .get(h)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        let sid = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|kv| kv.trim().strip_prefix("toloka_sid="))
            .next()
            .unwrap_or("")
            .to_string();
        let mut h = HeaderMap::new();
        let key = uri.path_and_query().map_or("", |p| p.as_str()).to_string();
        match uri.path() {
            "/login.php" => {
                if method != Method::POST {
                    s.login_pages += 1;
                    let g = s.guest(&mut h, false);
                    s.note(&method, &uri, &sid, 200, &g);
                    return html(StatusCode::OK, h, &site.login_form);
                }
                s.logins += 1;
                s.last_login = json!({
                    "body": String::from_utf8_lossy(&body),
                    "cookie": get(header::COOKIE),
                    "userAgent": get(header::USER_AGENT),
                    "referer": get(header::REFERER),
                    "origin": get(header::ORIGIN),
                    "contentType": get(header::CONTENT_TYPE),
                });
                let form = parse_query(&String::from_utf8_lossy(&body));
                let is = |k: &str, v: &str| form.first(k) == Some(v.as_bytes());
                let good = is("username", "stub-user")
                    && is("password", "stub pass&=")
                    && is("autologin", "on")
                    && is("ssl", "on")
                    && is("redirect", "index.php?")
                    && is("login", "Вхід");
                if s.login_mode == "nosid" {
                    add_cookie(&mut h, LAST_VISIT);
                    s.note(&method, &uri, "", 200, "");
                    return html(StatusCode::OK, h, &site.login_form);
                }
                if s.login_mode == "guest" || !good {
                    let g = s.guest(&mut h, true);
                    s.note(&method, &uri, "", 200, &g);
                    return html(StatusCode::OK, h, &site.login_form);
                }
                let session = format!("u{}", s.logins);
                s.issued += 1;
                let new_sid = format!("s{}", s.issued);
                s.owner.insert(new_sid.clone(), session.clone());
                s.current.insert(session, new_sid.clone());
                // Сначала чужой sid: Go берёт последний.
                add_cookie(&mut h, "toloka_sid=x0; path=/");
                add_cookie(
                    &mut h,
                    &format!("toloka_sid={new_sid}; path=/; secure; HttpOnly"),
                );
                add_cookie(
                    &mut h,
                    &format!(
                        "toloka_data={USER_DATA}; expires=Sat, 19-Dec-2027 10:00:00 GMT; path=/; secure; HttpOnly"
                    ),
                );
                add_cookie(&mut h, LAST_VISIT);
                s.note(&method, &uri, "", 302, &new_sid);
                redirect(h, "index.php")
            }
            "/download.php" => {
                s.downloads += 1;
                let id = q.get("id");
                let Some(session) = s.owner.get(&sid).cloned() else {
                    s.note(&method, &uri, &sid, 302, "");
                    return redirect(h, "/login.php?redirect=download.php");
                };
                let hit = {
                    let n = s.hits.entry(key).or_default();
                    *n += 1;
                    *n
                };
                if id.ends_with("92") && hit == 1 {
                    s.note(&method, &uri, &sid, 429, "");
                    return html(StatusCode::TOO_MANY_REQUESTS, h, "Too Many Requests");
                }
                let issued = s.rotate(&mut h, &session);
                if id.ends_with("90") {
                    s.note(&method, &uri, &sid, 404, &issued);
                    return html(StatusCode::NOT_FOUND, h, "<html>not found</html>");
                }
                if id.ends_with("91") {
                    s.note(&method, &uri, &sid, 200, &issued);
                    return html(StatusCode::OK, h, "<html>not a torrent</html>");
                }
                s.note(&method, &uri, &sid, 200, &issued);
                h.insert(
                    header::CONTENT_TYPE,
                    "application/x-bittorrent".parse().unwrap(),
                );
                (StatusCode::OK, h, torrent(&id)).into_response()
            }
            path => {
                let Some(rest) = path.strip_prefix("/f") else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                let (cat, start) = rest.split_once('-').unwrap_or((rest, ""));
                let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
                if !digits(cat) || (rest.contains('-') && !digits(start)) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                s.pages += 1;
                if cat == BROKEN_CAT {
                    s.note(&method, &uri, &sid, 500, "");
                    return html(StatusCode::INTERNAL_SERVER_ERROR, h, "boom");
                }
                if cat == NOT_FOUND_CAT && start.is_empty() {
                    s.note(&method, &uri, &sid, 404, "");
                    return html(StatusCode::NOT_FOUND, h, &listing(cat, ""));
                }
                if cat == EMPTY_BODY_CAT && start.is_empty() {
                    s.note(&method, &uri, &sid, 200, "");
                    return StatusCode::OK.into_response();
                }
                let hit = {
                    let n = s.hits.entry(key).or_default();
                    *n += 1;
                    *n
                };
                if cat == RATE_LIMITED_CAT && start.is_empty() && hit <= 2 {
                    s.note(&method, &uri, &sid, 429, "");
                    return html(StatusCode::TOO_MANY_REQUESTS, h, "Too Many Requests");
                }
                let session = s.owner.get(&sid).cloned().unwrap_or_default();
                if session.is_empty() || s.current.get(&session) != Some(&sid) {
                    s.note(&method, &uri, &sid, 302, "");
                    return redirect(h, &format!("/login.php?redirect=f{cat}"));
                }
                let issued = s.rotate(&mut h, &session);
                s.note(&method, &uri, &sid, 200, &issued);
                if s.refuse_all || cat == WALL_CAT {
                    return html(StatusCode::OK, h, &site.login_form);
                }
                if cat == MAINTENANCE_CAT {
                    return html(
                        StatusCode::OK,
                        h,
                        "<html><head><title>Toloka</title></head><body>Технічні роботи</body></html>",
                    );
                }
                let mut rows = String::new();
                if start.is_empty() {
                    if let Some((_, at)) = SYNTHETIC.iter().find(|(c, _)| *c == cat) {
                        rows = site
                            .synthetic
                            .replace('@', at)
                            .replace("%RETITLE%", if s.retitle { " Оновлено" } else { "" });
                    }
                    for (id, title) in small(cat) {
                        rows += &row(id, title, "2.5&nbsp;GB", "2026-12-17 10:30");
                        rows.push('\n');
                    }
                }
                html(StatusCode::OK, h, &listing(cat, &rows))
            }
        }
    }

    let site = Site {
        state,
        login_form: fixture("login_form.html"),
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
    let t = &mut cfg.trackers.toloka;
    t.host = host.into();
    t.fetch_mode = String::new();
    t.cookie = String::new();
    t.login.u = user.into();
    t.login.p = password.into();
    t.parse_delay = 1;
    cfg
}

/// Сессия браузера для домена сайта: без неё вход позвал бы браузер.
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
    cron.run("toloka", op, &parse_query(query)).await.unwrap()
}

static COOLDOWN: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"login on cooldown for [0-9hms.]+").unwrap());

fn mask(s: &str) -> String {
    COOLDOWN
        .replace_all(s, "login on cooldown for <d>")
        .into_owned()
}

/// Итог `parse` в виде эталона (`result` генератора).
fn result(res: Result<ParseResult, (ParseResult, CronError)>) -> Value {
    let (r, err) = match res {
        Ok(r) => (r, None),
        Err((r, e)) => (r, Some(e)),
    };
    let mut v = json!({
        "status": r.status, "fetched": r.fetched, "added": r.added, "updated": r.updated,
        "skipped": r.skipped, "failed": r.failed, "by_category": r.by_category,
    });
    if let Some(e) = err {
        v["error"] = json!(mask(&e.message));
    }
    v
}

/// `text` генератора: строки ответа по алфавиту или текст ошибки.
fn text(res: Result<String, CronError>) -> Value {
    match res {
        Ok(s) => json!({"text": sorted_lines(&s)}),
        Err(e) => json!({"error": mask(&e.message)}),
    }
}

fn take(state: &Shared) -> Value {
    let mut s = state.lock().unwrap();
    let v = json!({
        "logins": s.logins, "pages": s.pages, "downloads": s.downloads, "loginPages": s.login_pages,
    });
    (s.logins, s.pages, s.downloads, s.login_pages) = (0, 0, 0, 0);
    s.log.clear();
    v
}

fn take_log(state: &Shared) -> Value {
    json!(std::mem::take(&mut state.lock().unwrap().log))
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
            if let Some(t) = row["createTime"]
                .as_str()
                .and_then(gotime::parse_rfc3339_strict)
                && t >= start
            {
                row["createTime"] = json!("<now>");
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

/// Файл задач в виде эталона: «сегодня» и номер цикла замаскированы.
fn tasks_after(data: &Path) -> Value {
    let mut tasks: Value =
        serde_json::from_slice(&std::fs::read(data.join("temp/toloka_taskParse.json")).unwrap())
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

fn sorted_lines(s: &str) -> String {
    let mut lines: Vec<&str> = s.split('\n').collect();
    lines.sort_unstable();
    lines.join("\n")
}

/// Эталон без адресов трекеров в magnet: Go-шный toloka публикует анонс с
/// личным ключом, здесь он вырезается (осознанное отличие).
fn without_trackers(rows: &Value) -> Value {
    let mut rows = rows.clone();
    for row in rows.as_object_mut().unwrap().values_mut() {
        if let Some(m) = row["magnet"].as_str() {
            let cut = m.find("&tr=").unwrap_or(m.len());
            row["magnet"] = json!(m[..cut].to_string());
        }
    }
    rows
}

fn with_host(v: &Value, host: &str) -> Value {
    serde_json::from_str(&v.to_string().replace(host, "http://HOST")).unwrap()
}

// Раздел 140 (документальное HD) у Go без типов, и все его строки
// пропускаются; здесь они пишутся, как в C# (осознанное отличие от Go). Его
// синтетика та же, что у раздела 12 (документалистика, правила фильмов), и оба
// обходят только задачи — у них одно прошлое. Поэтому эталон дополняется так:
// строка «140 - 0» в ответе `parselatest`, `.torrent` раздела 140 (их столько
// же, сколько у раздела 12) и записи раздела 140 — записи раздела 12 с номером
// 4NN вместо 5NN и своим magnet.

/// Ответ `parselatest` эталона со страницей 0 раздела 140.
fn with_doc_hd_line(text: &Value) -> Value {
    let text = text.as_str().unwrap();
    json!(sorted_lines(&format!("{text}\n140 - 0")))
}

/// Запросы `.torrent` раздела 140 (номера 4NN) и раздела 12 (5NN) в журнале
/// сайта с последнего `take` и сколько sid выдали запросы раздела 140.
fn doc_downloads(state: &Shared) -> (i64, i64, i64) {
    let s = state.lock().unwrap();
    let rows: Vec<(&str, &str)> = s
        .log
        .iter()
        .filter_map(|l| l.strip_prefix("GET /download.php?id="))
        .filter_map(|l| Some((l.split(' ').next()?, l.rsplit(' ').next()?)))
        .filter(|(id, _)| id.len() == 3)
        .collect();
    let count = |first: char, issued: bool| {
        let n = rows
            .iter()
            .filter(|(id, sid)| id.starts_with(first) && (!issued || !sid.is_empty()))
            .count();
        i64::try_from(n).unwrap()
    };
    (count('4', false), count('5', false), count('4', true))
}

/// `take` и счётчики эталона с `.torrent` раздела 140: их `extra`, ровно
/// столько же у раздела 12. Третье — sid, выданные запросами раздела 140.
fn take_with_doc_hd(state: &Shared, want: &Value, extra: i64) -> (Value, Value, i64) {
    let (hd, docs, sids) = doc_downloads(state);
    assert_eq!((hd, docs), (extra, extra), "forum 140 and 12 downloads");
    let mut want = want.clone();
    want["downloads"] = json!(want["downloads"].as_i64().unwrap() + extra);
    (take(state), want, sids)
}

/// Сохранённая кука эталона: сайт нумерует sid по порядку, и номер
/// последнего больше на число sid, выданных запросами раздела 140.
fn shifted_sid(auth: &str, by: i64) -> String {
    let (head, n) = auth.rsplit_once("toloka_sid=s").unwrap();
    format!("{head}toloka_sid=s{}", n.parse::<i64>().unwrap() + by)
}

/// magnet раздачи поддельного сайта без адресов трекеров: хеш `info` из
/// [`torrent`].
fn magnet_of(id: &str) -> String {
    use sha1::{Digest, Sha1};
    let name = format!("toloka-{id}");
    let info = format!("d6:lengthi{id}e4:name{}:{name}e", name.len());
    let hash: String = Sha1::digest(info.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("magnet:?xt=urn:btih:{hash}&dn={name}")
}

/// Бакет эталона с записями раздела 140: копии записей раздела 12.
fn with_doc_hd_rows(rows: &Value) -> Value {
    let mut rows = rows.clone();
    let map = rows.as_object_mut().unwrap();
    let docs: Vec<(String, Value)> = map
        .iter()
        .filter_map(|(url, row)| {
            let id = url.strip_prefix("http://HOST/t")?;
            (id.len() == 3 && id.starts_with('5')).then(|| (id.to_string(), row.clone()))
        })
        .collect();
    for (id, mut row) in docs {
        let hd = format!("4{}", &id[1..]);
        let url = format!("http://HOST/t{hd}");
        if let Some(m) = row["magnet"].as_str() {
            // Расчёт хеша сверяется с Go на записи раздела 12.
            assert_eq!(m.split("&tr=").next(), Some(magnet_of(&id).as_str()));
            row["magnet"] = json!(magnet_of(&hd));
        }
        row["url"] = json!(url);
        map.insert(url, row);
    }
    rows
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let want = golden();
    let state: Shared = Arc::new(Mutex::new(SiteState {
        login_mode: "ok",
        ..SiteState::default()
    }));
    let host = serve_site(state.clone()).await;

    // Основной прогон: вход (сессии нет), все операции через маршруты.
    let (_dir, data) = tmp();
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::write(data.join("temp/toloka_taskParse.json"), PLANTED_TASKS).unwrap();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let (cron, fetcher) = setup(cfg.clone(), db.clone(), &data, "");
    let start = GoTime::now();
    let ops = &want["ops"];
    assert!(cron.has_route("toloka", "parsealltask"));

    for (name, query) in [("first", ""), ("second", ""), ("pageOne", "page=1")] {
        if name == "second" {
            state.lock().unwrap().retitle = true;
        }
        let reply = run(&cron, "parse", query).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        let w = &ops[name]["result"];
        let mut expected = w.clone();
        expected["text"] = json!(format!(
            "fetched={} +{} ~{} ={} failed={}",
            w["fetched"], w["added"], w["updated"], w["skipped"], w["failed"]
        ));
        assert_eq!(reply.body, expected, "{name}");
        if name == "first" {
            // Порядок sid: страница и все .torrent страницы — со снимком куки,
            // следующая страница — с последним sid из ответов.
            assert_eq!(take_log(&state), want["firstLog"], "request log");
            let login = state.lock().unwrap().last_login.clone();
            assert_eq!(with_host(&login, &host), want["login"], "login form");
        }
        if name == "pageOne" {
            assert_eq!(
                take_log(&state),
                want["pageOneLog"],
                "request log of page 1"
            );
        }
        assert_eq!(take(&state), ops[name]["requests"], "requests of {name}");
    }

    let reply = run(&cron, "updatetasksparse", "").await;
    assert_eq!(
        reply.raw.as_deref(),
        ops["updatetasksparse"]["body"].as_str()
    );
    assert_eq!(take(&state), ops["updatetasksparse"]["requests"]);

    let reply = run(&cron, "parselatest", "pages=2").await;
    assert_eq!(reply.body["status"], "ok", "{}", reply.body);
    assert_eq!(
        json!({"text": sorted_lines(reply.body["text"].as_str().unwrap())}),
        json!({"text": with_doc_hd_line(&ops["parselatest"]["result"]["text"])})
    );
    // 23 новые раздачи, 429 у 492 и два отказа (490 и 491).
    let (got, want_requests, mut doc_hd_sids) =
        take_with_doc_hd(&state, &ops["parselatest"]["requests"], 26);
    assert_eq!(got, want_requests);

    // Без force страница 140 уже пройдена сегодня; с force — снова 490 и 491.
    for (name, query, extra) in [
        ("parsealltask", "", 0),
        ("parsealltaskForce", "force=true", 2),
    ] {
        let reply = run(&cron, "parsealltask", query).await;
        assert_eq!(reply.body["status"], "ok", "{name}: {}", reply.body);
        assert_eq!(
            json!({"text": sorted_lines(reply.body["text"].as_str().unwrap())}),
            ops[name]["result"],
            "{name}"
        );
        let (got, want_requests, sids) = take_with_doc_hd(&state, &ops[name]["requests"], extra);
        assert_eq!(got, want_requests, "requests of {name}");
        doc_hd_sids += sids;
    }

    assert_eq!(
        fetcher.sessions().load_auth("127.0.0.1").0,
        shifted_sid(want["savedAuth"].as_str().unwrap(), doc_hd_sids)
    );
    assert_eq!(tasks_after(&data), want["tasks"]);
    let got = dump(&db, &host, start);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (key, rows) in expected {
        assert_eq!(
            got.get(key),
            Some(&without_trackers(&with_doc_hd_rows(rows))),
            "bucket {key}"
        );
    }

    // Следующие прогоны — по той же базе, каждый со своим каталогом Data.
    let parser = |cfg: ulov_config::Config, saved: &str| {
        let (dir, data) = tmp();
        let (cron, fetcher) = setup(cfg, db.clone(), &data, saved);
        (toloka::Parser::new(cron.ctx().clone()), fetcher, dir)
    };
    let auth_names = |f: &Fetcher| cookie_names(&[f.sessions().load_auth("127.0.0.1").0.as_str()]);

    let (p, f, _d) = parser(cfg.clone(), "toloka_sid=dead; toloka_ssl=1; toloka_data=x;");
    let mut dead = json!({"parse": result(p.parse(0).await)});
    dead["parsealltask"] = text(p.parse_all_task(false).await);
    dead["afterDeath"] = json!(auth_names(&f));
    dead["parselatest"] = text(p.parse_latest(1).await);
    // `parselatest` снова качает 490 и 491.
    let (got, want_requests, _) = take_with_doc_hd(&state, &want["dead"]["requests"], 2);
    dead["requests"] = got;
    dead["savedAuth"] = json!(auth_names(&f));
    let mut want_dead = want["dead"].clone();
    want_dead["parselatest"]["text"] = with_doc_hd_line(&want_dead["parselatest"]["text"]);
    want_dead["requests"] = want_requests;
    assert_eq!(dead, want_dead, "dead cookie");

    state.lock().unwrap().refuse_all = true;
    let (p, _f, _d) = parser(cfg.clone(), "");
    let mut storm = json!({"parsealltask": text(p.parse_all_task(false).await)});
    storm["parse"] = result(p.parse(0).await);
    storm["parselatest"] = text(p.parse_latest(1).await);
    storm["requests"] = take(&state);
    assert_eq!(storm, want["storm"], "every page refused");
    assert!(p.cookie().is_empty());
    state.lock().unwrap().refuse_all = false;

    let (p, _f, _d) = parser(config(&host, "stub-user", "wrong"), "");
    let guest = json!({
        "first": result(p.parse(0).await),
        "second": result(p.parse(0).await),
        "updatetasksparse": json!(mask(&p.update_tasks_parse().await.err().unwrap().message)),
        "requests": take(&state),
    });
    assert_eq!(guest, want["guest"], "guest session");

    state.lock().unwrap().login_mode = "nosid";
    let (p, _f, _d) = parser(cfg.clone(), "");
    let nosid = json!({"parse": result(p.parse(0).await), "requests": take(&state)});
    assert_eq!(nosid, want["nosid"], "login without toloka_sid");
    state.lock().unwrap().login_mode = "ok";

    let (p, _f, _d) = parser(config(&host, "", ""), "");
    let unconfigured = json!({
        "first": result(p.parse(0).await),
        "second": result(p.parse(0).await),
        "requests": take(&state),
    });
    assert_eq!(unconfigured, want["unconfigured"], "unconfigured");
}

#[tokio::test(flavor = "multi_thread")]
async fn error_replies_carry_the_login_status() {
    let state: Shared = Arc::new(Mutex::new(SiteState {
        login_mode: "guest",
        ..SiteState::default()
    }));
    let host = serve_site(state.clone()).await;
    let (_dir, data) = tmp();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let (cron, _) = setup(cfg, db, &data, "");
    let reply = run(&cron, "parse", "").await;
    assert_eq!(reply.status, 500);
    assert_eq!(
        reply.body,
        json!({"error": "toloka: login returned a guest session (userid=-1, credentials refused): not authorized", "status": "work_login"})
    );
    for op in ["updatetasksparse", "parsealltask", "parselatest"] {
        let reply = run(&cron, op, "").await;
        assert_eq!(reply.status, 500, "{op}");
        assert_eq!(reply.body["status"], "work_login", "{op}");
        assert!(
            reply.body["error"]
                .as_str()
                .unwrap()
                .starts_with("toloka: login on cooldown for "),
            "{op}: {}",
            reply.body
        );
    }
    // Один вход на все четыре операции: остальные ждут паузу.
    assert_eq!(state.lock().unwrap().logins, 1);
}
