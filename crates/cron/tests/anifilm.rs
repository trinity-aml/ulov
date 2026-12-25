//! anifilm: `parse` против поддельного каталога со входом (синтетика в
//! UTF-8) и сверка с настоящим Go-парсером (`tests/golden/anifilm.json`,
//! `tools/cron-golden/anifilm.go`): ответы, запросы (форма входа, кука,
//! Referer), сохранённые сессии, журнал, база и время бакетов в индексе.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, name_to_hash};

const GUEST_HEADER: &str =
    r#"<a rel="nofollow" href="/account/login"><i class="material-icons">input</i></a>"#;
const MEMBER_HEADER: &str = r#"<a rel="nofollow" href="/account/logout">Выход</a>"#;
const MAINT: &str = concat!(
    r#"<html><body>Технические работы <div class="releases__item"><a class="releases__image" href="/releases/999-maint"></a>"#,
    r#"<a class="releases__title-russian" href="/releases/999-maint">Заглушка</a></div></body></html>"#
);
const EMPTY: &str = concat!(
    "<!DOCTYPE html>\n<html lang=\"ru\"><head><title>Релизы — AniFilm</title></head><body>\n",
    "<nav class=\"navigation\">%HEADER%</nav>\n<div class=\"releases\"><div class=\"js-pagination-content\"></div></div>\n</body></html>\n"
);

fn fixture(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/anifilm")
        .join(name);
    std::fs::read(path).ok()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/anifilm.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("anifilm must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `anifilmSite` генератора.
struct Site {
    phase: &'static str,
    login: &'static str,
    issued: usize,
    sessions: HashSet<String>,
    requests: Vec<Value>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl Site {
    fn fresh_sessions() -> HashSet<String> {
        HashSet::from(["cfg".to_string()])
    }
}

type Shared = Arc<Mutex<Site>>;

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// Значение куки `name` из заголовка `Cookie` (первое, как `r.Cookie`).
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    header(headers, "cookie").split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn html(status: StatusCode, body: impl Into<Vec<u8>>) -> Response {
    (
        status,
        [("content-type", "text/html; charset=utf-8")],
        body.into(),
    )
        .into_response()
}

fn login_page(mode: &str) -> String {
    let input = match mode {
        "alt" => r#"<input type="hidden" value="tok&amp;1" name="YII_CSRF_TOKEN" />"#,
        "nocsrf" => r#"<input type="hidden" name="token" value="x" />"#,
        _ => r#"<input type="hidden" name="YII_CSRF_TOKEN" value="tok&amp;1" />"#,
    };
    format!(
        "<html><head><title>Вход — AniFilm</title></head><body><form id=\"login-form\" action=\"/account/login\" method=\"post\">{input}{}{}</form></body></html>",
        r#"<input name="LoginForm[username]"><input type="password" name="LoginForm[password]">"#,
        r#"<input name="LoginForm[pass]" style="display:none">"#
    )
}

async fn login(
    site: Shared,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let target = uri.path_and_query().unwrap().as_str().to_string();
    let cookie = header(&headers, "cookie");
    let mode = site.lock().unwrap().login;
    if method != Method::POST {
        site.lock().unwrap().requests.push(json!({
            "method": "GET", "uri": target, "cookie": cookie,
        }));
        let mut r = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8");
        if mode != "nocookie" {
            r = r
                .header("set-cookie", "YII_CSRF_TOKEN=c1; Path=/; HttpOnly")
                .header("set-cookie", "PHPSESSID=guest; Path=/");
        }
        return r.body(axum::body::Body::from(login_page(mode))).unwrap();
    }
    let text = String::from_utf8(body.to_vec()).unwrap();
    let mut s = site.lock().unwrap();
    s.requests.push(json!({
        "method": "POST", "uri": target, "body": text, "cookie": cookie,
        "content-type": header(&headers, "content-type"),
        "referer": header(&headers, "referer"),
    }));
    if mode == "fail500" {
        return html(StatusCode::INTERNAL_SERVER_ERROR, "server error");
    }
    let form = parse_query(&text);
    let csrf = cookie_value(&headers, "YII_CSRF_TOKEN");
    if form.get("YII_CSRF_TOKEN") == "tok&1"
        && form.get("LoginForm[username]") == "stub-user"
        && form.get("LoginForm[password]") == "stub pass&="
        && form.has("LoginForm[pass]")
        && form.get("LoginForm[pass]").is_empty()
        && (mode == "nocookie" || csrf.is_some())
    {
        s.issued += 1;
        let value = format!("s{}", s.issued);
        s.sessions.insert(value.clone());
        if mode == "samesid" {
            s.sessions.insert("guest".into());
        }
        let mut r = Response::builder()
            .status(StatusCode::FOUND)
            .header("location", "/");
        if mode != "nocookie" && mode != "samesid" {
            r = r
                .header("set-cookie", format!("PHPSESSID={value}; Path=/"))
                .header("set-cookie", format!("remember=r{value}; Path=/"));
        }
        return r.body(axum::body::Body::empty()).unwrap();
    }
    // Отказ: форма и новая гостевая сессия.
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/html; charset=utf-8")
        .header("set-cookie", "PHPSESSID=guest2; Path=/")
        .body(axum::body::Body::from(login_page(mode)))
        .unwrap()
}

/// `.torrent` номера id: длина — id·1000 байт (`anifilmTorrent`).
fn torrent(id: &str) -> Vec<u8> {
    let ann = "http://tracker.example/announce";
    let name = format!("anifilm-{id}.mkv");
    format!(
        "d8:announce{}:{ann}4:infod6:lengthi{id}000e4:name{}:{name}ee",
        ann.len(),
        name.len()
    )
    .into_bytes()
}

async fn handle(
    State(site): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    if path == "/account/login" {
        return login(site, method, uri, headers, body).await;
    }
    let Some(rest) = path.strip_prefix("/releases/") else {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    };
    let target = uri.path_and_query().unwrap().as_str().to_string();
    let (phase, held, member) = {
        let mut s = site.lock().unwrap();
        s.requests.push(json!({
            "method": "GET", "uri": target, "cookie": header(&headers, "cookie"),
        }));
        let member = cookie_value(&headers, "PHPSESSID").is_some_and(|v| s.sessions.contains(&v));
        (s.phase, s.held.take(), member)
    };
    if let Some((held, release)) = held {
        held.notify_one();
        release.notified().await;
    }
    let head = if member { MEMBER_HEADER } else { GUEST_HEADER };
    let page = |b: Vec<u8>| -> Vec<u8> {
        let mut out = Vec::with_capacity(b.len());
        let pat = b"%HEADER%";
        let mut i = 0;
        while i < b.len() {
            if b[i..].starts_with(pat) {
                out.extend_from_slice(head.as_bytes());
                i += pat.len();
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        out
    };
    if let Some(n) = rest.strip_prefix("page/") {
        let q = parse_query(uri.query().unwrap_or(""));
        let cat = q.get("category");
        if phase == "maint" {
            return html(StatusCode::OK, MAINT);
        }
        if phase == "forbidden" && cat == "special" && n == "1" {
            return StatusCode::FORBIDDEN.into_response();
        }
        let status = if cat == "ona" && n == "2" {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        let body = fixture(&format!("{phase}_{cat}_{n}.html"))
            .or_else(|| fixture(&format!("list_{cat}_{n}.html")))
            .unwrap_or_else(|| EMPTY.as_bytes().to_vec());
        return html(status, page(body));
    }
    if let Some(id) = rest.strip_prefix("download-torrent/") {
        if !member {
            return html(StatusCode::FORBIDDEN, "Forbidden");
        }
        if id == "9004" {
            return (StatusCode::FORBIDDEN, torrent(id)).into_response();
        }
        let t = |status: StatusCode, body: Vec<u8>| {
            (status, [("content-type", "application/x-bittorrent")], body).into_response()
        };
        return match id {
            "9001" => t(StatusCode::NOT_FOUND, torrent(id)),
            "9002" => t(StatusCode::OK, Vec::new()),
            "9003" => html(
                StatusCode::OK,
                "<html><body>Скачивание недоступно</body></html>",
            ),
            "9005" => t(
                StatusCode::OK,
                b"d8:announce30:http://tracker.example/announcee".to_vec(),
            ),
            _ => t(StatusCode::OK, torrent(id)),
        };
    }
    if rest.starts_with("500-") {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let body = fixture(&format!("{phase}_release_{rest}.html"))
        .or_else(|| fixture(&format!("release_{rest}.html")));
    match body {
        Some(b) => {
            let status = if rest.starts_with("404-") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            html(status, page(b))
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn serve_site(site: Shared) -> String {
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str, user: &str, password: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.anifilm;
    ts.host = host.into();
    ts.login.u = user.into();
    ts.login.p = password.into();
    ts.parse_delay = 0;
    ts.log = true;
    cfg.log_parsers = true;
    cfg
}

/// Парсер со своим хранилищем сессий (`<data>/cookie`), как `own` генератора.
fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> (Arc<Cron>, Arc<Fetcher>) {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db.clone(), fetcher.clone(), data);
    (cron, fetcher)
}

/// Ответ маршрута: код и тело.
async fn reply(cron: &Cron, query: &str) -> Value {
    let r = cron
        .run("anifilm", "parse", &parse_query(query))
        .await
        .unwrap();
    let mut body = r.body;
    body["code"] = json!(r.status);
    body
}

/// `anifilmMaskTime`: не раньше start — `<now>`; на 2·k суток раньше
/// прогона — `<now-Nd>`.
fn mask_time(v: &str, start: GoTime, end: GoTime) -> Value {
    let Some(t) = gotime::parse_rfc3339_strict(v) else {
        return json!(v);
    };
    if t >= start {
        return json!("<now>");
    }
    for d in (2..=140).step_by(2) {
        let shift = i128::from(d) * 86_400 * 1_000_000_000;
        let n = t.unix_nanos();
        if n >= start.unix_nanos() - shift && n <= end.unix_nanos() - shift {
            return json!(format!("<now-{d}d>"));
        }
    }
    json!(v)
}

/// Бакеты и индекс, как `anifilmDump` генератора.
fn dump(db: &Arc<Db>, start: GoTime) -> (Value, Value) {
    db.save_changes_to_file_now().unwrap();
    let end = GoTime::now();
    let mut buckets = serde_json::Map::new();
    let mut index = serde_json::Map::new();
    for (key, info) in db.master_entries() {
        let when = gotime::format_rfc3339_nano(info.update_time);
        index.insert(key.clone(), mask_time(&when, start, end));
        let b = db.open_read_no_cache(&key).unwrap();
        let mut rows: serde_json::Map<String, Value> =
            serde_json::from_value(serde_json::to_value(&b).unwrap()).unwrap();
        for row in rows.values_mut() {
            for k in ["createTime", "updateTime"] {
                if let Some(v) = row.get(k).and_then(Value::as_str).map(str::to_string) {
                    row[k] = mask_time(&v, start, end);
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

/// Отличие от Go: раздача, у которой страница раздачи в этот раз не
/// качалась, сохраняет название из базы вместе с « [1080p]». У Go название
/// берётся из списка: метка пропадает, `quality` падает до 480, смена
/// названия сбрасывает `ffprobe_tryingdata`, в журнал идёт `updated` без
/// метки, а повтор карточки в том же прогоне — `updated` вместо `skipped`.
/// Переводит итог Rust в эту форму и проверяет, что отличие ровно такое и
/// задевает столько записей, прогонов и строк журнала, сколько ожидается.
fn as_go_1080p(got: &mut Value, want: &Value) {
    const LABEL: &str = " [1080p]";
    let mut rows = 0;
    for (key, bucket) in got["buckets"].as_object_mut().unwrap() {
        for (url, row) in bucket.as_object_mut().unwrap() {
            let go = &want["buckets"][key][url];
            let title = row["title"].as_str().unwrap();
            if go["title"]
                .as_str()
                .map(|t| format!("{t}{LABEL}"))
                .as_deref()
                != Some(title)
            {
                continue;
            }
            assert_eq!(
                (&row["quality"], &go["quality"]),
                (&json!(1080), &json!(480)),
                "{url}"
            );
            let tries = row.get("ffprobe_tryingdata");
            assert!(
                tries.is_none() || tries == go.get("ffprobe_tryingdata"),
                "{url}"
            );
            for k in ["title", "quality", "ffprobe_tryingdata"] {
                match go.get(k) {
                    Some(v) => row[k] = v.clone(),
                    None => drop(row.as_object_mut().unwrap().remove(k)),
                }
            }
            rows += 1;
        }
    }
    assert_eq!(rows, 9, "records that keep the label");

    for run in ["broken", "full", "samesid"] {
        let (g, w) = (&got[run], &want[run]);
        assert_eq!(
            g["updated"].as_i64().unwrap() + 1,
            w["updated"].as_i64().unwrap(),
            "{run}"
        );
        assert_eq!(
            g["skipped"].as_i64().unwrap() - 1,
            w["skipped"].as_i64().unwrap(),
            "{run}"
        );
        got[run] = w.clone();
    }

    let mut only_go: Vec<String> = want["log"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_string())
        .collect();
    let mut relabeled = 0;
    for line in got["log"].as_array().unwrap() {
        let line = line.as_str().unwrap();
        if let Some(i) = only_go.iter().position(|l| l == line) {
            only_go.swap_remove(i);
            continue;
        }
        let go = line
            .strip_suffix(LABEL)
            .filter(|_| line.starts_with("updated "));
        let i = go
            .and_then(|go| only_go.iter().position(|l| l == go))
            .unwrap_or_else(|| panic!("log line Go does not have: {line}"));
        only_go.swap_remove(i);
        relabeled += 1;
    }
    assert!(relabeled > 0);
    assert_eq!(only_go.len(), 3, "{only_go:?}");
    assert!(
        only_go.iter().all(|l| l.starts_with("updated ")),
        "{only_go:?}"
    );
    got["log"] = want["log"].clone();
}

/// Файл сессии домена 127.0.0.1 без времени (`korsarsSession`).
fn session(dir: &Path) -> Value {
    let Ok(raw) = std::fs::read(dir.join("cookie/127.0.0.1.json")) else {
        return json!("missing");
    };
    let mut v: Value = serde_json::from_slice(&raw).unwrap();
    if v.get("auth_saved_at").is_some() {
        v["auth_saved_at"] = json!("<time>");
    }
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let want = golden();
    let site: Shared = Arc::new(Mutex::new(Site {
        phase: "normal",
        login: "normal",
        issued: 0,
        sessions: Site::fresh_sessions(),
        requests: Vec::new(),
        held: None,
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &work));
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let take = || {
        let reqs = std::mem::take(&mut site.lock().unwrap().requests);
        if reqs.is_empty() {
            Value::Null
        } else {
            Value::Array(reqs)
        }
    };
    macro_rules! run {
        ($name:expr, $cron:expr, $query:expr) => {{
            got.insert($name.into(), reply(&$cron, $query).await);
            requests.insert($name.into(), take());
        }};
    }

    let (c, _) = setup(config("", "stub-user", "stub pass&="), &db, &work);
    assert!(c.has_route("anifilm", "parse"));
    for op in ["updatetasksparse", "parsealltask", "parselatest"] {
        assert!(!c.has_route("anifilm", op), "{op}");
    }
    run!("conf", c, "");
    // Логина нет: гостевые страницы разбираются, .torrent — 403.
    let dir = work.join("noauth");
    let (c, f) = setup(config(&host, "", ""), &db, &dir);
    run!("noauth", c, "");
    f.sessions().flush();
    got.insert("noauth_session".into(), session(&dir));
    // Логин из пробелов: входа нет, а гостевая страница — ошибка.
    let dir = work.join("blank");
    let (c, f) = setup(config(&host, " ", "x"), &db, &dir);
    run!("blank", c, "");
    f.sessions().flush();
    got.insert("blank_session".into(), session(&dir));
    // Вход не удался: страницы гостевые, каждая — ошибка. Второй прогон
    // того же парсера — в паузе входа, без запроса формы.
    // У refused кука из конфига — одни пробелы: вход всё равно нужен.
    for mode in ["nocsrf", "fail500", "nocookie", "refused"] {
        let dir = work.join(mode);
        site.lock().unwrap().login = mode;
        let mut c = config(&host, "stub-user", "stub pass&=");
        if mode == "refused" {
            c.trackers.anifilm.login.p = "wrong".into();
            c.trackers.anifilm.cookie = " \t".into();
        }
        let (c, f) = setup(c, &db, &dir);
        run!(mode, c, "");
        f.sessions().flush();
        got.insert(format!("{mode}_session"), session(&dir));
        if mode == "nocsrf" {
            run!("nocsrf_again", c, "");
        }
    }
    // Вход без кук, но гостевая сессия стала участником: кука — со страницы
    // входа. Сайт потом её забывает.
    let dir = work.join("samesid");
    site.lock().unwrap().login = "samesid";
    let (c, f) = setup(cfg.clone(), &db, &dir);
    run!("samesid", c, "");
    f.sessions().flush();
    got.insert("samesid_session".into(), session(&dir));
    site.lock().unwrap().sessions.remove("guest");

    // Пауза входа держит, только пока сессию никто не сбросил: на страницах
    // не AniFilm гостя не узнать, и второй прогон формы не запрашивает.
    {
        let mut s = site.lock().unwrap();
        s.login = "nocsrf";
        s.phase = "maint";
    }
    let (c, _) = setup(cfg.clone(), &db, &work.join("cooldown"));
    run!("cooldown", c, "");
    run!("cooldown_again", c, "");
    site.lock().unwrap().phase = "normal";

    // Вход с токеном value до name.
    let main = work.join("main");
    site.lock().unwrap().login = "alt";
    let (p, pf) = setup(cfg.clone(), &db, &main);
    run!("first", p, "");
    site.lock().unwrap().login = "normal";
    run!("second", p, "");
    // disable_trackers не проверяется.
    let mut disabled = cfg.clone();
    disabled.disable_trackers = vec![" ANIFILM ".into()];
    p.update_config(disabled);
    run!("third", p, "");
    p.update_config(cfg.clone());

    // Правки базы. У первого «Евангелиона» пропал magnet, у второго лишний
    // тип: с fullparse createTime старше сохранённого, и запись без
    // изменений меняется на месте, когда бакет пишется из-за соседней.
    let edit = |name: &str, original: &str, url: &str, field: &str, value: Value| {
        let key = name_to_hash(name, original);
        let mut b = db.open_read(&key).unwrap();
        let url = format!("{host}{url}");
        let mut row = b[&url].as_deref().unwrap().clone();
        row.insert(field.into(), value);
        b.insert(url, Some(row.into()));
        db.save_bucket(&key, b, GoTime::now());
    };
    edit(
        "Евангелион",
        "Evangelion",
        "/releases/110-eva-tv",
        "magnet",
        json!(" "),
    );
    edit(
        "Евангелион",
        "Evangelion",
        "/releases/111-eva-movie",
        "types",
        json!(["anime", "serial"]),
    );
    run!("full", p, "fullparse=true");
    // Типы записей бакета сразу после прогона: позже их перепишут обычные
    // прогоны.
    let eva = db
        .open_read(&name_to_hash("Евангелион", "Evangelion"))
        .unwrap();
    let types: serde_json::Map<String, Value> = eva
        .iter()
        .map(|(u, row)| (u.clone(), row.as_ref().unwrap()["types"].clone()))
        .collect();
    got.insert("full_types".into(), Value::Object(types));
    // Страницы не AniFilm: пустые, сессия остаётся.
    site.lock().unwrap().phase = "maint";
    run!("maint", p, "");

    // У Naruto пропал magnet: страница раздачи и .torrent снова.
    edit(
        "Naruto",
        "Naruto",
        "/releases/102-naruto",
        "magnet",
        json!(" "),
    );
    site.lock().unwrap().phase = "changed";
    run!("changed", p, "");

    // Бакет «Сломанный / Broken» не читается: страница serials/2 — failed.
    std::fs::create_dir_all(db.path_db(&name_to_hash("Сломанный", "Broken"))).unwrap();
    site.lock().unwrap().phase = "broken";
    run!("broken", p, "");

    // 403 на разделе посреди обхода: сессия сброшена, дальше всё гостевое;
    // следующий прогон входит заново.
    site.lock().unwrap().phase = "forbidden";
    run!("forbidden", p, "");
    site.lock().unwrap().phase = "normal";
    run!("after_forbidden", p, "");
    // .torrent 403 посреди страницы: раздача до него записывается.
    site.lock().unwrap().phase = "dl403";
    run!("dl403", p, "");
    site.lock().unwrap().phase = "normal";
    run!("after_dl403", p, "");
    // Сайт забыл сессии: восстановления внутри прогона нет.
    site.lock().unwrap().sessions = Site::fresh_sessions();
    run!("expired", p, "");
    run!("relogin", p, "");
    pf.sessions().flush();
    got.insert("main_session".into(), session(&main));

    // Сохранённая сессия (хост с // в конце): вход не нужен.
    let (c, _) = setup(
        config(&format!("{host}//"), "stub-user", "stub pass&="),
        &db,
        &main,
    );
    run!("saved", c, "");

    // Мёртвая сохранённая сессия: возраст не проверяется, вход не нужен, и
    // весь прогон гостевой; файл сессии удаляется.
    let dir = work.join("dead");
    std::fs::create_dir_all(dir.join("cookie")).unwrap();
    let old = GoTime::now().unix_nanos() / 1_000_000_000 - 48 * 3600;
    std::fs::write(
        dir.join("cookie/127.0.0.1.json"),
        format!(r#"{{"domain":"127.0.0.1","auth_cookie":"PHPSESSID=dead","auth_saved_at":{old}}}"#),
    )
    .unwrap();
    let (c, f) = setup(cfg.clone(), &db, &dir);
    run!("dead", c, "");
    f.sessions().flush();
    got.insert("dead_session".into(), session(&dir));

    // Кука из конфига: живая без логина и мёртвая с логином (входа нет).
    let dir = work.join("cfg_live");
    let mut live = config(&host, "", "");
    live.trackers.anifilm.cookie = " PHPSESSID=cfg ".into();
    site.lock().unwrap().phase = "dl403";
    let (c, f) = setup(live, &db, &dir);
    run!("cfg_live", c, "");
    site.lock().unwrap().phase = "normal";
    f.sessions().flush();
    got.insert("cfg_live_session".into(), session(&dir));
    let dir = work.join("cfg_dead");
    let mut dead = config(&host, "stub-user", "stub pass&=");
    dead.trackers.anifilm.cookie = "PHPSESSID=nope".into();
    let (c, f) = setup(dead, &db, &dir);
    run!("cfg_dead", c, "");
    f.sessions().flush();
    got.insert("cfg_dead_session".into(), session(&dir));

    // Второй прогон, пока первый ждёт ответа, — «work».
    let (busy, _) = setup(cfg.clone(), &db, &dir);
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    site.lock().unwrap().held = Some((held.clone(), release.clone()));
    let first = {
        let busy = busy.clone();
        tokio::spawn(async move { reply(&busy, "").await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&busy, "").await);
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    take();

    // Отказ соединения: и вход, и страницы.
    let (c, _) = setup(
        config("http://127.0.0.1:1", "stub-user", "stub pass&="),
        &db,
        &work.join("down"),
    );
    run!("down", c, "");

    let log = std::fs::read_to_string(work.join("log/anifilm.log")).unwrap();
    let mut lines: Vec<String> = log
        .trim()
        .split('\n')
        .map(|l| l.split_once(" | ").map_or(l, |(_, rest)| rest).to_string())
        .collect();
    lines.sort();
    got.insert("requests".into(), Value::Object(requests));
    got.insert("log".into(), json!(lines));
    let (buckets, index) = dump(&db, start);
    got.insert("buckets".into(), buckets);
    got.insert("index".into(), index);
    let mut got: Value =
        serde_json::from_str(&Value::Object(got).to_string().replace(&host, "http://HOST"))
            .unwrap();
    as_go_1080p(&mut got, &want);

    let (want, got) = (want.as_object().unwrap(), got.as_object().unwrap());
    let keys: BTreeSet<&String> = want.keys().chain(got.keys()).collect();
    for key in keys {
        if key == "buckets" || key == "requests" {
            let (w, g) = (&want[key], &got[key]);
            let names: BTreeSet<&String> = w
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

/// `parseDelay` — перед каждой страницей раздела со второй; между разделами
/// и перед страницами раздач паузы нет.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    async fn site(State(log): State<Arc<PauseLog>>, uri: Uri) -> Response {
        log.request(uri.to_string());
        html(StatusCode::OK, EMPTY.replace("%HEADER%", MEMBER_HEADER))
    }
    let log: Arc<PauseLog> = Arc::default();
    let app = axum::Router::new().fallback(site).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&host, "", "");
    cfg.trackers.anifilm.parse_delay = 300;
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let (c, _) = setup(cfg, &db, root.path());
    c.ctx().record_pauses(log.clone());
    assert_eq!(reply(&c, "").await["status"], "ok");
    let want: Vec<String> = [
        "serials",
        "ova",
        "ona",
        "movies",
        "dorams",
        "special",
        "hentai",
        "short-serials",
    ]
    .iter()
    .flat_map(|cat| {
        [
            format!("/releases/page/1?category={cat}"),
            "pause 300".into(),
            format!("/releases/page/2?category={cat}"),
        ]
    })
    .collect();
    assert_eq!(log.take(), want);
}
