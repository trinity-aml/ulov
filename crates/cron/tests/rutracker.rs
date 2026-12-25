//! rutracker: все четыре операции `/cron/rutracker/*` против поддельного
//! трекера со входом и сверка с настоящим Go-парсером
//! (`tests/golden/rutracker.json`, `tools/cron-golden/rutracker.go`): ответы,
//! число запросов, форма входа, сохранённая сессия, задачи и база. Плюс
//! отказы входа (капча, неверный пароль, не настроено), мёртвая кука,
//! челлендж и форма входа после свежего входа.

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
use ulov_cron::cycle::Tasks;
use ulov_cron::rutracker::{self, Parsed};
use ulov_cron::{Cron, CronError, Reply};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend, decode_cp1251};
use ulov_filedb::Db;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;

#[path = "support/voices.rs"]
mod voices;

/// Раздел → замена @ в синтетических строках.
const SYNTHETIC: [(&str, &str); 4] = [("549", "1"), ("22", "1"), ("921", "2"), ("1105", "3")];

fn pager(cat: &str) -> Option<i64> {
    match cat {
        "2090" => Some(3),
        "549" => Some(2),
        "921" => Some(1),
        _ => None,
    }
}

const FIXTURE_CAT: &str = "2090";
const EMPTY_BODY_CAT: &str = "1666";
const NOT_FOUND_CAT: &str = "941";
const BROKEN_CAT: &str = "709";
const CHALLENGE_CAT: &str = "1950";
const WALL_CAT: &str = "2221";

const PLANTED_TASKS: &str = r#"{"2090":[{"updateTime":"0001-01-01T00:00:00","page":7}],"709":[{"updateTime":"0001-01-01T00:00:00","page":2}]}"#;

const FLARE_COOKIE: &str = "cf_clearance=stubcf; bb_guid=g1";
const FLARE_UA: &str = "Mozilla/5.0 GoldenBrowser";

const LOGIN_FORM: &str = r#"<html><head><title>rutracker.org</title></head><body><form action="login.php" method="post"><input type="text" name="login_username" value=""><input type="password" name="login_password" value="">%s<input type="submit" name="login" value="Вход"></form></body></html>"#;
const CAPTCHA: &str = r#"<input type="hidden" name="cap_sid" value="9753a5746b94b964b6d70c2fdadaf3df"><img src="/captcha/pic.php"><input type="text" name="cap_code_9753a5746b94b964b6d70c2fdadaf3df" value="">"#;

static FIXTURE_PAGER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Страница <b>1</b> из <b>[0-9]+</b>").unwrap());

/// Кодировка CP1251, собранная из [`decode_cp1251`], как у генератора.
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
        .join("tests/fixtures/rutracker")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/rutracker.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local rutracker must not need the browser");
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
    topics: i64,
    issued: usize,
    sessions: HashSet<String>,
    login_mode: &'static str,
    challenge: bool,
    login_wall: bool,
    retitle: bool,
    /// Раздел 507 отдаёт строку [`TBBT_ROW`]; в эталоне Go раздела нет.
    tbbt: bool,
    flaky: HashSet<String>,
    last_login: Value,
}

type Shared = Arc<Mutex<SiteState>>;

struct Site {
    state: Shared,
    listing: String,
    synthetic: String,
    known: HashSet<&'static str>,
}

fn pager_html(cat: &str) -> String {
    pager(cat).map_or_else(String::new, |n| {
        format!(r#"<table><tr><td class="nav">Страница <b>1</b> из <b>{n}</b></td></tr></table>"#)
    })
}

fn listing(cat: &str, rows: &str) -> String {
    format!(
        r#"<html><head><title>rutracker.org</title></head><body><table class="vf-table vf-tor forumline forum">{rows}</table>{}</body></html>"#,
        pager_html(cat)
    )
}

fn topic(id: &str) -> (StatusCode, String) {
    let n: i64 = id.parse().unwrap_or(0);
    let mut magnet = format!(
        r#"<a href="magnet:?xt=urn:btih:{n:040x}&amp;tr=http%3A%2F%2Fbt.t-ru.org%2Fann%3Fmagnet" class="med magnet-link">magnet</a>"#
    );
    let mut when = "18-Дек-26 21:47";
    let suffix = if id.len() > 2 {
        &id[id.len() - 2..]
    } else {
        id
    };
    match suffix {
        "90" => magnet.clear(),
        "91" => {
            return (
                StatusCode::NOT_FOUND,
                "<html><title>rutracker.org</title><body>Тема не найдена</body></html>".into(),
            );
        }
        "93" => when = "18.12.26 21:47",
        "94" => when = "07.03.69 9:05",
        "95" => when = "30.02.26 10:00",
        "96" => {
            magnet =
                format!(r#"<a href="magnet:?xt=urn:btih:{n:040x}" class="magnet-link">magnet</a>"#)
        }
        "97" => when = "18.12.26  21:47",
        _ => {}
    }
    (
        StatusCode::OK,
        format!(
            r#"<html><head><title>rutracker.org</title></head><body><table class="topic"><tr><td><a class="p-link small" href="viewtopic.php?t={id}">{when}</a></td></tr><tr><td>{magnet}</td></tr></table></body></html>"#
        ),
    )
}

fn html(status: StatusCode, body: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=windows-1251")],
        cp1251(body),
    )
        .into_response()
}

/// Тот же сайт, что у `rutrackerSite` в tools/cron-golden/rutracker.go.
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
        let authed = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|kv| kv.trim().strip_prefix("bb_session="))
            .next()
            .is_some_and(|v| s.sessions.contains(v));
        match uri.path() {
            "/forum/login.php" => {
                s.logins += 1;
                s.last_login = json!({
                    "method": method.as_str(),
                    "body": String::from_utf8_lossy(&body),
                    "cookie": get(header::COOKIE),
                    "userAgent": get(header::USER_AGENT),
                    "referer": get(header::REFERER),
                    "origin": get(header::ORIGIN),
                    "contentType": get(header::CONTENT_TYPE),
                });
                let form = parse_query(&String::from_utf8_lossy(&body));
                let good = form.first("login_username") == Some(b"stub-user".as_slice())
                    && form.first("login_password") == Some(b"stub pass&=".as_slice())
                    && form.first("login") == Some(b"\xc2\xf5\xee\xe4".as_slice());
                if s.login_mode == "captcha" {
                    return html(StatusCode::OK, &LOGIN_FORM.replace("%s", CAPTCHA));
                }
                if s.login_mode == "reject" || !good {
                    return html(StatusCode::OK, &LOGIN_FORM.replace("%s", ""));
                }
                s.issued += 1;
                let id = format!("s{}", s.issued);
                s.sessions.insert(id.clone());
                let mut h = HeaderMap::new();
                h.append(
                    header::SET_COOKIE,
                    format!("bb_session={id}; path=/forum/; HttpOnly")
                        .parse()
                        .unwrap(),
                );
                h.append(
                    header::SET_COOKIE,
                    format!("bb_data=1-{id}; expires=Fri, 01 Jan 2100 00:00:00 GMT; path=/forum/")
                        .parse()
                        .unwrap(),
                );
                h.insert(header::LOCATION, "index.php".parse().unwrap());
                (StatusCode::FOUND, h).into_response()
            }
            "/forum/viewforum.php" => {
                s.pages += 1;
                let cat = q.get("f");
                let start = q.get("start");
                if !site.known.contains(cat.as_str()) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                if s.challenge && cat == CHALLENGE_CAT {
                    return StatusCode::FORBIDDEN.into_response();
                }
                if cat == BROKEN_CAT && start.is_empty() {
                    return html(StatusCode::INTERNAL_SERVER_ERROR, "boom");
                }
                if !authed || (s.login_wall && cat == WALL_CAT) {
                    return html(StatusCode::OK, &LOGIN_FORM.replace("%s", ""));
                }
                if cat == EMPTY_BODY_CAT && start.is_empty() {
                    return StatusCode::OK.into_response();
                }
                if cat == NOT_FOUND_CAT && start.is_empty() {
                    return html(
                        StatusCode::NOT_FOUND,
                        "<html><title>rutracker.org</title><body>Форум не найден</body></html>",
                    );
                }
                let page = if start.is_empty() {
                    0
                } else {
                    start.parse::<i64>().unwrap_or(0) / 50
                };
                let synth = SYNTHETIC.iter().find(|(c, _)| *c == cat).map(|(_, at)| *at);
                let body = match synth {
                    _ if page == 0 && cat == FIXTURE_CAT => site.listing.clone(),
                    _ if page == 0 && s.tbbt && cat == NEW_CAT.0 => listing(&cat, TBBT_ROW),
                    Some(at) if page == 0 => {
                        let rows = site
                            .synthetic
                            .replace('@', at)
                            .replace("%RETITLE%", if s.retitle { " Обновлено" } else { "" });
                        listing(&cat, &rows)
                    }
                    _ => listing(&cat, ""),
                };
                html(StatusCode::OK, &body)
            }
            "/forum/viewtopic.php" => {
                s.topics += 1;
                let id = q.get("t");
                if id.ends_with("92") && s.flaky.insert(id.clone()) {
                    return html(StatusCode::SERVICE_UNAVAILABLE, "busy");
                }
                let (status, body) = topic(&id);
                html(status, &body)
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    let fixture_listing = fixture("cleared_listing.html");
    let site = Site {
        state,
        listing: FIXTURE_PAGER
            .replace_all(&fixture_listing, "Страница <b>1</b> из <b>3</b>")
            .into_owned(),
        synthetic: fixture("synthetic_rows.html"),
        known: rutracker::CATEGORIES.iter().map(|c| c.id).collect(),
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
    let t = &mut cfg.trackers.rutracker;
    t.host = host.into();
    t.alias = String::new();
    t.fetch_mode = String::new();
    t.cookie = String::new();
    t.login.u = user.into();
    t.login.p = password.into();
    t.parse_delay = 0;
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

/// Свой каталог Data на прогон, общая база; `saved` — кука входа с прошлого
/// запуска.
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
    cron.run("rutracker", op, &parse_query(query))
        .await
        .unwrap()
}

/// Итог `parse` в виде эталона (`result` генератора).
fn result(res: Result<Parsed, (Parsed, CronError)>) -> Value {
    let (r, err) = match res {
        Ok(r) => (r, None),
        Err((r, e)) => (r, Some(e)),
    };
    let mut v = json!({
        "status": r.status, "fetched": r.fetched, "added": r.added, "updated": r.updated,
        "skipped": r.skipped, "duplicates": r.duplicates, "failed": r.failed,
        "by_category": r.per_category,
    });
    if let Some(e) = err {
        v["error"] = json!(e.message);
    }
    v
}

fn err_text<T>(res: Result<T, CronError>) -> Value {
    match res {
        Ok(_) => Value::Null,
        Err(e) => json!(e.message),
    }
}

fn take(state: &Shared) -> Value {
    let mut s = state.lock().unwrap();
    let v = json!({"logins": s.logins, "pages": s.pages, "topics": s.topics});
    (s.logins, s.pages, s.topics) = (0, 0, 0);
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
            if let Some(t) = row["createTime"]
                .as_str()
                .and_then(gotime::parse_rfc3339_strict)
                && t >= start
            {
                row["createTime"] = json!("<now>");
            }
            for k in ["voices", "languages"] {
                if let Some(arr) = row.get_mut(k).and_then(Value::as_array_mut) {
                    arr.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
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
        serde_json::from_slice(&std::fs::read(data.join("temp/rutracker_taskParse.json")).unwrap())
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

fn with_host(v: &Value, host: &str) -> Value {
    serde_json::from_str(&v.to_string().replace(host, "http://HOST")).unwrap()
}

// Три отличия от Go, на которые поправлен эталон (поддельный сайт отвечает на
// все разделы таблицы порта, а неуказанные — пустым списком без пейджера):
// - раздел 507 («Теория большого взрыва»): у Go его нет. `parse` обходит его
//   последним — `"507": 0` в `by_category` и ещё одна страница; задача у него
//   одна, как у такого же пустого раздела 505;
// - опустевших архивов спорта 2000, 1999, 1609 и 261 нет: ни страниц, ни задач;
// - задачи — страницы 0..N-1 по «Страница 1 из N», а не 0..N, как у Go: у 2090
//   (из 3), 549 (из 2) и 921 (из 1) на одну задачу меньше.

/// Новый раздел и раздел-образец: оба пустые, без пейджера, их обходит `parse`.
const NEW_CAT: (&str, &str) = ("507", "505");
const DROPPED_CATS: [&str; 4] = ["2000", "1999", "1609", "261"];

/// Итог `parse` эталона, дошедшего до конца таблицы.
fn with_new_cat(result: &Value) -> Value {
    let mut result = result.clone();
    let by = result["by_category"].as_object_mut().unwrap();
    assert!(by.insert(NEW_CAT.0.into(), json!(0)).is_none());
    result
}

/// Счётчики эталона со страницами, которых у Go больше (`pages` < 0) или
/// меньше.
fn with_pages(requests: &Value, pages: i64) -> Value {
    let mut requests = requests.clone();
    requests["pages"] = json!(requests["pages"].as_i64().unwrap() + pages);
    requests
}

/// Задачи эталона в виде порта.
fn ours_tasks(mut tasks: Tasks) -> Tasks {
    for cat in DROPPED_CATS {
        assert!(tasks.remove(cat).is_some(), "{cat}");
    }
    for (cat, list) in &mut tasks {
        if let Some(n) = pager(cat) {
            let before = list.len();
            list.retain(|t| t.page < n);
            assert_eq!(before - list.len(), 1, "{cat}");
        }
    }
    let like = tasks[NEW_CAT.1].clone();
    assert!(tasks.insert(NEW_CAT.0.into(), like).is_none());
    tasks
}

/// Тело `updatetasksparse` эталона в виде порта. Запись тела сверяется с Go
/// на самом эталоне: `Reply::tasks` повторяет его до байта.
fn ours_tasks_body(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap();
    let tasks: Tasks = serde_json::from_value(v["tasks"].clone()).unwrap();
    assert_eq!(Reply::tasks(&tasks).raw.as_deref(), Some(body));
    Reply::tasks(&ours_tasks(tasks)).raw.unwrap()
}

/// Файл задач эталона (после маски) в виде порта.
fn ours_tasks_file(tasks: &Value) -> Value {
    let tasks: Tasks = serde_json::from_value(tasks.clone()).unwrap();
    serde_json::to_value(ours_tasks(tasks)).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("rutracker", &mut want);
    let state: Shared = Arc::new(Mutex::new(SiteState {
        sessions: HashSet::from(["stub".to_string()]),
        login_mode: "ok",
        ..SiteState::default()
    }));
    let host = serve_site(state.clone()).await;

    // Основной прогон: вход, все операции через маршруты.
    let (_dir, data) = tmp();
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::write(data.join("temp/rutracker_taskParse.json"), PLANTED_TASKS).unwrap();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let (cron, fetcher) = setup(cfg.clone(), db.clone(), &data, "");
    let start = GoTime::now();
    let ops = &want["ops"];
    assert!(cron.has_route("rutracker", "parsealltask"));

    for (name, query) in [("first", ""), ("second", ""), ("pageOne", "page=1")] {
        if name == "second" {
            state.lock().unwrap().retitle = true;
        }
        let reply = run(&cron, "parse", query).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        let w = &ops[name]["result"];
        let mut expected = with_new_cat(w);
        expected["text"] = json!(format!(
            "fetched={} +{} ~{} ={} dup={} failed={}",
            w["fetched"], w["added"], w["updated"], w["skipped"], w["duplicates"], w["failed"]
        ));
        assert_eq!(reply.body, expected, "{name}");
        // Раздел 507.
        assert_eq!(
            take(&state),
            with_pages(&ops[name]["requests"], 1),
            "requests of {name}"
        );
        if name == "first" {
            let login = state.lock().unwrap().last_login.clone();
            assert_eq!(with_host(&login, &host), want["login"], "login form");
        }
    }

    let reply = run(&cron, "updatetasksparse", "").await;
    assert_eq!(
        reply.raw.unwrap(),
        ours_tasks_body(ops["updatetasksparse"]["body"].as_str().unwrap())
    );
    // Корни: четырёх архивов нет, 507 есть.
    assert_eq!(
        take(&state),
        with_pages(&ops["updatetasksparse"]["requests"], -3)
    );

    let reply = run(&cron, "parselatest", "pages=2").await;
    assert_eq!(reply.body["status"], "ok");
    assert_eq!(
        sorted_lines(reply.body["text"].as_str().unwrap()),
        ops["parselatest"]["text"].as_str().unwrap()
    );
    // Первые две страницы: нет страницы 1 у 921 и четырёх архивов, есть 507.
    assert_eq!(
        take(&state),
        with_pages(&ops["parselatest"]["requests"], -4)
    );

    // Без force — страницы, которых не прошёл parselatest: нет 3 у 2090 и 2 у
    // 549. С force — все задачи: нет трёх последних страниц и четырёх
    // архивов, есть 507.
    for (name, query, pages) in [
        ("parsealltask", "", -2),
        ("parsealltaskForce", "force=true", -6),
    ] {
        let reply = run(&cron, "parsealltask", query).await;
        assert_eq!(
            reply.body,
            json!({"status": "ok", "text": ops[name]["text"]}),
            "{name}"
        );
        assert_eq!(
            take(&state),
            with_pages(&ops[name]["requests"], pages),
            "requests of {name}"
        );
    }

    assert_eq!(
        fetcher.sessions().load_auth("127.0.0.1").0,
        want["savedAuth"].as_str().unwrap()
    );
    assert_eq!(tasks_after(&data), ours_tasks_file(&want["tasks"]));
    let got = dump(&db, &host, start);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(&unescaped_magnets(rows)), "bucket {key}");
    }

    // Следующие прогоны — по той же базе, каждый со своим каталогом Data.
    let parser = |cfg: ulov_config::Config, saved: &str| {
        let (dir, data) = tmp();
        let (cron, _) = setup(cfg, db.clone(), &data, saved);
        (rutracker::Parser::new(cron.ctx().clone()), dir)
    };

    let (p, _d) = parser(cfg.clone(), "bb_session=dead; bb_data=x");
    let dead = json!({"result": result(p.parse(0).await), "requests": take(&state)});
    let want_dead = json!({
        "result": with_new_cat(&want["dead"]["result"]),
        "requests": with_pages(&want["dead"]["requests"], 1),
    });
    assert_eq!(dead, want_dead, "dead cookie");

    state.lock().unwrap().login_mode = "captcha";
    let (p, _d) = parser(cfg.clone(), "");
    let captcha = json!({
        "first": result(p.parse(0).await),
        "second": result(p.parse(0).await),
        "updatetasksparse": err_text(p.update_tasks_parse().await),
        "requests": take(&state),
    });
    assert_eq!(captcha, want["captcha"], "captcha");

    state.lock().unwrap().login_mode = "ok";
    let (p, _d) = parser(config(&host, "stub-user", "wrong"), "");
    let reject = json!({
        "first": result(p.parse(0).await),
        "second": result(p.parse(0).await),
        "parsealltask": err_text(p.parse_all_task(false).await),
        "parselatest": err_text(p.parse_latest(1).await),
        "requests": take(&state),
    });
    assert_eq!(reject, want["reject"], "rejected password");

    let (p, _d) = parser(config(&host, "", ""), "");
    let unconfigured = json!({
        "parse": result(p.parse(0).await),
        "updatetasksparse": err_text(p.update_tasks_parse().await),
        "requests": take(&state),
    });
    assert_eq!(unconfigured, want["unconfigured"], "unconfigured");

    state.lock().unwrap().challenge = true;
    let (p, _d) = parser(cfg.clone(), "bb_session=stub");
    let challenge = json!({
        "parse": result(p.parse(0).await),
        "parselatest": err_text(p.parse_latest(1).await),
        "requests": take(&state),
    });
    assert_eq!(challenge, want["challenge"], "challenge");
    state.lock().unwrap().challenge = false;

    state.lock().unwrap().login_wall = true;
    let (p, _d) = parser(cfg.clone(), "bb_session=stub");
    let wall = json!({
        "parse": result(p.parse(0).await),
        "updatetasksparse": err_text(p.update_tasks_parse().await),
        "requests": take(&state),
    });
    // parse доходит до 507; updatetasksparse встаёт на 2221 в начале таблицы.
    let mut want_wall = want["wall"].clone();
    want_wall["parse"] = with_new_cat(&want_wall["parse"]);
    want_wall["requests"] = with_pages(&want_wall["requests"], 1);
    assert_eq!(wall, want_wall, "login wall");
    // Корень раздела с формой входа — сессия мертва, и кука забыта.
    assert!(p.cookie().is_empty());
}

/// Go пишет magnet со страницы темы как есть, с `&amp;tr=`; порт его
/// разэкранирует (осознанное отличие, см. `rutracker.rs`).
fn unescaped_magnets(rows: &Value) -> Value {
    let mut rows = rows.clone();
    for row in rows.as_object_mut().unwrap().values_mut() {
        if let Some(m) = row["magnet"].as_str() {
            row["magnet"] = json!(m.replace("&amp;", "&"));
        }
    }
    rows
}

/// Строка раздела 507 в разметке синтетики; тема 50701 — обычная страница
/// темы с magnet.
const TBBT_ROW: &str = r#"<tr id="tr-50701" class="hl-tr">
<td class="vf-col-t-title tt"><div class="torTopic">
<a id="tt-50701" href="viewtopic.php?t=50701" class="torTopic bold tt-text">Теория большого взрыва / The Big Bang Theory / Сезон: 12 / Серии: 1-24 из 24 (Марк Сендровски) [2018-2019, США, комедия, WEB-DL 1080p] MVO</a></div></td>
<td class="vf-col-tor"><span class="seedmed" title="Seeders"><b>15</b></span> | <span class="leechmed" title="Leechers"><b>2</b></span>
<a href="dl.php?t=50701" class="small tr-dl dl-stub">20.5&nbsp;GB</a>
</td>
<td class="vf-col-last-post"><p>2026-12-18 21:47</p></td>
</tr>
"#;

#[tokio::test(flavor = "multi_thread")]
async fn forum_507_rows_are_stored_as_serials() {
    // Раздел 507 (отличие от Go): parse обходит его, и раздача пишется
    // сериалом с именем и годом по правилам сериалов.
    let state: Shared = Arc::new(Mutex::new(SiteState {
        sessions: HashSet::from(["stub".to_string()]),
        login_mode: "ok",
        tbbt: true,
        ..SiteState::default()
    }));
    let host = serve_site(state.clone()).await;
    let (_dir, data) = tmp();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let (cron, _) = setup(cfg, db.clone(), &data, "bb_session=stub");
    let reply = run(&cron, "parse", "").await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body["by_category"]["507"], 1);
    let url = format!("{host}/forum/viewtopic.php?t=50701");
    let key = "теориябольшоговзрыва:thebigbangtheory";
    let bucket = db.open_read_no_cache(key).unwrap();
    let row = bucket[&url].as_ref().unwrap();
    assert_eq!(row["types"], json!(["serial"]));
    assert_eq!(row["name"], "Теория большого взрыва");
    assert_eq!(row["originalname"], "The Big Bang Theory");
    assert_eq!(row["relased"], 2018);
    assert_eq!(row["sid"], 15);
    // NBSP из &nbsp; остаётся, как у Go (см. эталон).
    assert_eq!(row["sizeName"], "20.5\u{a0}GB");
    assert_eq!(
        row["magnet"],
        format!(
            "magnet:?xt=urn:btih:{:040x}&tr=http%3A%2F%2Fbt.t-ru.org%2Fann%3Fmagnet",
            50701
        )
    );
}

#[test]
fn golden_keeps_escaped_magnets() {
    // Эталон должен содержать magnet с «&amp;tr=»: иначе сверка выше не
    // проверяет разэкранирование.
    let value = golden();
    let escaped = value["buckets"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|b| b.as_object().unwrap().values())
        .filter(|row| row["magnet"].as_str().unwrap_or("").contains("&amp;tr="))
        .count();
    assert!(escaped > 0);
}

#[test]
fn golden_dates_are_fixed_not_dynamic() {
    // Даты строк — из страниц, в прошлом: маска «сейчас» в эталоне не нужна.
    let value = golden();
    for bucket in value["buckets"].as_object().unwrap().values() {
        for row in bucket.as_object().unwrap().values() {
            let ct = row["createTime"].as_str().unwrap();
            assert!(!ct.starts_with('<'), "{ct}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn error_replies_carry_the_login_status() {
    let state: Shared = Arc::new(Mutex::new(SiteState {
        login_mode: "reject",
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
        json!({"error": "rutracker: login failed — credentials rejected: not authorized", "status": "work_login"})
    );
    for op in ["updatetasksparse", "parsealltask", "parselatest"] {
        let reply = run(&cron, op, "").await;
        assert_eq!(reply.status, 500, "{op}");
        assert_eq!(reply.body["status"], "work_login", "{op}");
        assert!(
            reply.body["error"]
                .as_str()
                .unwrap()
                .starts_with("rutracker: not retrying login for "),
            "{op}: {}",
            reply.body
        );
    }
    // Один вход на все четыре операции: остальные ждут паузу.
    assert_eq!(state.lock().unwrap().logins, 1);
}
