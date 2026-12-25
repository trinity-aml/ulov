//! selezen: все четыре операции против поддельного сайта и сверка с
//! настоящим Go-парсером (`tests/golden/selezen.json`,
//! `tools/cron-golden/selezen.go`): ответы, запросы, заголовки, форма входа,
//! сохранённая сессия, файлы задач и база.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, GoTime, gotime};

#[path = "support/pauses.rs"]
mod pauses;
use pauses::pages_and_pauses;

#[path = "support/voices.rs"]
mod voices;

const USER: &str = "golden_duck";

const HEADER_NAMES: [&str; 7] = [
    "Accept",
    "Accept-Language",
    "Content-Type",
    "Cookie",
    "Origin",
    "Referer",
    "User-Agent",
];

static PAGE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^/relizy-ot-selezen/page/([0-9]+)/$").unwrap());
static DETAIL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^/relizy-ot-selezen/([0-9]+)-").unwrap());
static COOLDOWN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"retry in [0-9ms]+").unwrap());

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/selezen")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/selezen.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local selezen must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn blocks(text: &str) -> BTreeMap<String, String> {
    text.split("<!-- page: ")
        .skip(1)
        .filter_map(|part| {
            let (name, rows) = part.split_once(" -->\n")?;
            Some((name.to_string(), rows.to_string()))
        })
        .collect()
}

/// Страница раздачи участнику, как `selezenDetail`.
fn detail(id: u64) -> (StatusCode, String) {
    match id % 100 {
        1 => {
            return (
                StatusCode::NOT_FOUND,
                "<html><body>404</body></html>".into(),
            );
        }
        2 => {
            return (
                StatusCode::OK,
                r#"<html><body id="dle_root">Раздача без magnet</body></html>"#.into(),
            );
        }
        4 => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "<html><body>503</body></html>".into(),
            );
        }
        _ => {}
    }
    let amp = if id % 100 == 3 { "&amp;amp;" } else { "&amp;" };
    (
        StatusCode::OK,
        format!(
            r#"<html><body id="dle_root"><a href="magnet:?xt=urn:btih:{id:040x}{amp}dn=selezen-{id}{amp}tr=http%3A%2F%2Ftracker.example%2Fannounce">Скачать</a></body></html>"#
        ),
    )
}

#[derive(Default)]
struct Site {
    url: String,
    login: &'static str,
    session: String,
    issued: u32,
    pager: u32,
    maint: &'static str,
    cfg_cookie: bool,
    anon_page2: bool,
    root_maint: bool,
    moved: bool,
    bump: bool,
    listing: i64,
    detail: i64,
    logins: i64,
    other: i64,
    log: Vec<String>,
    headers: BTreeMap<String, BTreeMap<String, String>>,
    forms: Vec<BTreeMap<String, String>>,
    /// Запросы вперемешку с паузами (`delays_between_pages`).
    pauses: Arc<PauseLog>,
}

impl Site {
    fn note(&mut self, kind: &str, h: &HeaderMap) {
        self.headers.entry(kind.to_string()).or_insert_with(|| {
            HEADER_NAMES
                .iter()
                .map(|n| {
                    let v = h
                        .get(*n)
                        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                        .unwrap_or_default();
                    ((*n).to_string(), v)
                })
                .collect()
        });
    }

    fn take(&mut self) -> Value {
        let out = json!({"listing": self.listing, "detail": self.detail,
            "login": self.logins, "other": self.other});
        (self.listing, self.detail, self.logins, self.other) = (0, 0, 0, 0);
        out
    }

    fn member(&self, h: &HeaderMap) -> bool {
        let c = h
            .get(header::COOKIE)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default();
        (!self.session.is_empty() && c.contains(&format!("PHPSESSID={}", self.session)))
            || (self.cfg_cookie && c.contains("PHPSESSID=cfg"))
    }
}

#[derive(Clone)]
struct App {
    site: Arc<Mutex<Site>>,
    blocks: Arc<BTreeMap<String, String>>,
    snapshot: Arc<String>,
}

fn status(code: StatusCode, body: impl Into<axum::body::Body>) -> Response {
    let mut r = Response::new(body.into());
    *r.status_mut() = code;
    r
}

async fn handle(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut s = app.site.lock().unwrap();
    let mut member = s.member(&headers);
    s.log.push(format!(
        "{method} {} member={member}",
        uri.path_and_query().map_or("/", |p| p.as_str())
    ));
    let path = uri.path();
    s.pauses.request(path);
    let page = if path == "/relizy-ot-selezen/" {
        "1".to_string()
    } else {
        PAGE.captures(path)
            .map(|m| m[1].to_string())
            .unwrap_or_default()
    };
    if method == Method::POST && path == "/" {
        s.logins += 1;
        s.note("login", &headers);
        let form = parse_query(&String::from_utf8_lossy(&body));
        let seen: BTreeMap<String, String> =
            ["login", "login_name", "login_not_save", "login_password"]
                .iter()
                .filter(|k| form.has(k))
                .map(|k| ((*k).to_string(), form.get(k)))
                .collect();
        s.forms.push(seen);
        s.issued += 1;
        let n = s.issued;
        let mut h = HeaderMap::new();
        let mut add = |v: String| h.append(header::SET_COOKIE, v.parse().unwrap());
        return match s.login {
            "ok" => {
                s.session = format!("s{n}");
                add("dle_user_id=7; path=/".into());
                add(format!("PHPSESSID=s{n}; path=/; HttpOnly"));
                h.insert(header::LOCATION, "/".parse().unwrap());
                (StatusCode::FOUND, h).into_response()
            }
            "late" => {
                s.session = format!("s{n}");
                add("PHPSESSID= ; path=/".into());
                add(format!("PHPSESSID=s{n}"));
                (h, "<html><body>ok</body></html>").into_response()
            }
            _ => {
                add("dle_newpm=0; path=/".into());
                (h, "<html><body>Ошибка авторизации</body></html>").into_response()
            }
        };
    }
    if !page.is_empty() {
        s.listing += 1;
        s.note("listing", &headers);
        if page == s.maint || (page == "1" && s.root_maint) {
            return status(
                StatusCode::OK,
                "<html><body>Технические работы</body></html>",
            );
        }
        let mut body = match page.as_str() {
            "1" => {
                let mut body = app.snapshot.replace(
                    "/relizy-ot-selezen/page/1004/",
                    &format!("/relizy-ot-selezen/page/{}/", s.pager),
                );
                if s.moved {
                    body = body.replace(
                        "12962-falshivomonetchik-laffaire-bojarski-2025-web-dlrip-avc-ot-domino-selezen-d.html",
                        "12962-falshivomonetchik-2025.html",
                    );
                }
                if s.bump {
                    body = body.replacen(
                        r#"<i class="bx bx-chevrons-up"></i> 8 "#,
                        r#"<i class="bx bx-chevrons-up"></i> 9 "#,
                        1,
                    );
                }
                body.replace("https://selezen.top", &s.url)
            }
            "2" => {
                if s.anon_page2 {
                    member = false;
                }
                app.blocks["p2"].replace("%HOST%", &s.url)
            }
            "3" => app.blocks["p3"].clone(),
            _ => return status(StatusCode::NOT_FOUND, "<html><body>404</body></html>"),
        };
        if member {
            body = body.replacen(
                "<body",
                &format!(r#"<div class="user"><a href="/user/{USER}/">{USER}</a></div><body"#),
                1,
            );
        }
        return status(StatusCode::OK, body);
    }
    if let Some(m) = DETAIL.captures(path) {
        s.detail += 1;
        s.note("detail", &headers);
        if !member {
            return status(
                StatusCode::OK,
                r#"<html><body id="dle_root">Скачивание — после входа</body></html>"#,
            );
        }
        let (code, body) = detail(m[1].parse().unwrap());
        return status(code, body);
    }
    s.other += 1;
    status(StatusCode::OK, "<html><body>index</body></html>")
}

async fn serve_site(site: Arc<Mutex<Site>>) -> String {
    let app = App {
        site: site.clone(),
        blocks: Arc::new(blocks(&fixture("synthetic_cards.html"))),
        snapshot: Arc::new(fixture("relizy_guest.html")),
    };
    let router = axum::Router::new().fallback(handle).with_state(app);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    site.lock().unwrap().url.clone_from(&url);
    url
}

fn config(host: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.selezen;
    ts.host = host.into();
    ts.parse_delay = 0;
    ts.cookie.clear();
    ts.login.u = USER.into();
    ts.login.p = "pa ss&wörd".into();
    cfg
}

struct Run {
    cron: Arc<Cron>,
    fetcher: Arc<Fetcher>,
}

fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> Run {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db.clone(), fetcher.clone(), data);
    // Отметки задач — полночь в местной зоне; эталон снят в +03:00.
    cron.ctx()
        .set_local_zone(jiff::tz::TimeZone::fixed(jiff::tz::offset(3)));
    Run { cron, fetcher }
}

async fn call(run: &Run, op: &str, query: &str, host: &str) -> Value {
    let r = run
        .cron
        .run("selezen", op, &parse_query(query))
        .await
        .unwrap();
    if op == "updatetasksparse" && r.status == 200 {
        return json!({"code": 200, "raw": r.raw.unwrap()});
    }
    let mut body = r.body;
    if let Some(e) = body["error"].as_str() {
        body["error"] = json!(
            COOLDOWN
                .replace_all(e, "retry in <d>")
                .replace(host, "http://HOST")
        );
    }
    json!({"code": r.status, "body": body})
}

/// Файл задач, как `selezenTasksFile`.
fn tasks_file(dir: &Path) -> Value {
    let b = std::fs::read(dir.join("temp/selezen_taskParse.json")).unwrap();
    let mut tasks: Vec<serde_json::Map<String, Value>> = serde_json::from_slice(&b).unwrap();
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(3)))
        .strftime("%Y-%m-%dT00:00:00+03:00")
        .to_string();
    for t in &mut tasks {
        if t["updateTime"] == today.as_str() {
            t["updateTime"] = json!("<today>");
        }
        if t.get("parseAllCycleId")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.is_empty())
        {
            t["parseAllCycleId"] = json!("<cycle>");
        }
    }
    json!(tasks)
}

/// Бакеты в виде эталона, как `dumpBuckets`.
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
            if row["createTime"]
                .as_str()
                .and_then(gotime::parse_rfc3339_strict)
                .is_some_and(|t| t >= start)
            {
                row["createTime"] = json!("<now>");
            }
            // У Go это обход карты, и генератор их сортирует.
            for field in ["voices", "languages"] {
                if let Some(values) = row.get_mut(field).and_then(Value::as_array_mut) {
                    values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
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

fn tmp_in(root: &Path, name: &str) -> PathBuf {
    let d = root.join(name);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("selezen", &mut want);
    let site = Arc::new(Mutex::new(Site {
        pager: 7,
        maint: "4",
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    let db = Arc::new(Db::new(config(&host), &work));
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let start = GoTime::from_unix(i64::try_from(secs).unwrap(), 0);

    let mut replies = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    macro_rules! go {
        ($name:expr, $run:expr, $op:expr, $query:expr) => {{
            replies.insert($name.into(), call($run, $op, $query, &host).await);
            requests.insert($name.into(), site.lock().unwrap().take());
        }};
    }
    let flag = |f: &dyn Fn(&mut Site)| f(&mut site.lock().unwrap());
    let mask_headers = |h: BTreeMap<String, BTreeMap<String, String>>| {
        let raw = serde_json::to_string(&h)
            .unwrap()
            .replace(&host, "http://HOST");
        serde_json::from_str::<Value>(&raw).unwrap()
    };
    let mut sessions = serde_json::Map::new();
    let session_of = |run: &Run| json!(run.fetcher.sessions().load_auth("127.0.0.1").0);

    // Вход не настроен, трекер отключён, хоста нет, вход отвергнут.
    let a = tmp_in(&work, "a");
    let mut missing = config(&host);
    missing.trackers.selezen.login.u.clear();
    missing.trackers.selezen.login.p.clear();
    let r = setup(missing.clone(), &db, &a);
    assert!(r.cron.has_route("selezen", "parselatest"));
    go!("missing", &r, "parse", "");
    let mut nopass = config(&host);
    nopass.trackers.selezen.login.p.clear();
    go!("nopass", &setup(nopass, &db, &a), "parse", "");
    go!(
        "tasks_nocred",
        &setup(missing, &db, &a),
        "updatetasksparse",
        ""
    );
    let mut disabled = config(&host);
    disabled.disable_trackers = vec![" Selezen ".into()];
    go!("disabled", &setup(disabled, &db, &a), "parse", "");
    go!("nohost", &setup(config("  "), &db, &a), "parse", "");
    flag(&|s| s.login = "reject");
    let rejected = setup(config(&host), &db, &a);
    go!("login_reject", &rejected, "parse", "");
    go!("cooldown", &rejected, "parse", "");
    sessions.insert("reject".into(), session_of(&rejected));

    // Вход удался; страницы по диапазону.
    flag(&|s| {
        s.login = "ok";
        s.headers.clear();
    });
    let main = tmp_in(&work, "main");
    let p = setup(config(&host), &db, &main);
    go!("first", &p, "parse", "");
    let (first_log, headers) = {
        let mut s = site.lock().unwrap();
        (s.log.clone(), std::mem::take(&mut s.headers))
    };
    assert_eq!(json!(first_log), want["firstLog"]);
    assert_eq!(mask_headers(headers), want["headers"]);
    go!("second", &p, "parse", "parseFrom=1&parseTo=3");
    go!("reversed", &p, "parse", "parseFrom=3&parseTo=2");
    go!("page4", &p, "parse", "parseFrom=4");
    go!("page9", &p, "parse", "parseFrom=9");
    flag(&|s| {
        s.moved = true;
        s.bump = true;
    });
    go!("moved", &p, "parse", "");
    sessions.insert("first".into(), session_of(&p));

    // Сохранённая сессия читается при запуске; сайт её забыл; гостевая
    // страница посреди обхода. Хранилище пишет файл с задержкой.
    p.fetcher.sessions().flush();
    let s2 = setup(config(&host), &db, &main);
    go!("saved", &s2, "parse", "");
    flag(&|s| s.session.clear());
    go!("expired", &s2, "parse", "");
    flag(&|s| s.anon_page2 = true);
    go!("anon_mid", &s2, "parse", "parseFrom=1&parseTo=2");
    flag(&|s| s.anon_page2 = false);

    go!("tasks7", &s2, "updatetasksparse", "");
    flag(&|s| s.pager = 5);
    go!("tasks5", &s2, "updatetasksparse", "");
    flag(&|s| s.root_maint = true);
    go!("tasks_root_maint", &s2, "updatetasksparse", "");
    flag(&|s| s.root_maint = false);
    go!("latest2", &s2, "parselatest", "pages=2");
    for i in 1..=4 {
        go!(format!("all{i}"), &s2, "parsealltask", "");
    }
    go!("forced", &s2, "parsealltask", "force=true");
    go!("latest0", &s2, "parselatest", "pages=0");
    flag(&|s| s.anon_page2 = true);
    go!("all_auth", &s2, "parsealltask", "force=true");
    go!("latest_auth", &s2, "parselatest", "pages=2");
    flag(&|s| s.anon_page2 = false);
    assert_eq!(tasks_file(&main), want["tasks"]);

    // Задач нет: parsealltask и parselatest сначала строят их.
    let fresh_all = tmp_in(&work, "fresh_all");
    go!(
        "fresh_all",
        &setup(config(&host), &db, &fresh_all),
        "parsealltask",
        ""
    );
    let fresh_latest = tmp_in(&work, "fresh_latest");
    go!(
        "fresh_latest",
        &setup(config(&host), &db, &fresh_latest),
        "parselatest",
        ""
    );
    assert_eq!(tasks_file(&fresh_all), want["freshAllTasks"]);

    // Кука из конфига: входа нет, сбросить её нельзя.
    flag(&|s| {
        s.cfg_cookie = true;
        s.headers.clear();
    });
    let cfg_dir = tmp_in(&work, "cfg");
    let mut with_cookie = config(&host);
    with_cookie.trackers.selezen.cookie = " PHPSESSID=cfg ".into();
    let c = setup(with_cookie.clone(), &db, &cfg_dir);
    go!("config_cookie", &c, "parse", "");
    let cookie_headers = std::mem::take(&mut site.lock().unwrap().headers);
    assert_eq!(mask_headers(cookie_headers), want["cookieHeaders"]);
    flag(&|s| s.anon_page2 = true);
    go!("config_anon_mid", &c, "parse", "parseFrom=1&parseTo=2");
    flag(&|s| {
        s.anon_page2 = false;
        s.cfg_cookie = false;
    });
    go!("config_dead", &c, "parse", "");
    let mut cookie_only = with_cookie;
    cookie_only.trackers.selezen.login.u.clear();
    cookie_only.trackers.selezen.login.p.clear();
    go!(
        "config_nouser",
        &setup(cookie_only, &db, &cfg_dir),
        "parse",
        ""
    );
    let mut no_host = config("");
    no_host.trackers.selezen.cookie = "PHPSESSID=cfg".into();
    go!(
        "config_tasks_nohost",
        &setup(no_host, &db, &cfg_dir),
        "updatetasksparse",
        ""
    );

    // Пустой PHPSESSID перед настоящим.
    flag(&|s| s.login = "late");
    let late = setup(config(&host), &db, &tmp_in(&work, "late"));
    go!("late", &late, "parse", "");
    sessions.insert("late".into(), session_of(&late));

    // Задачи с диска не по порядку: parselatest берёт меньшие номера, а
    // пустую страницу тоже отмечает сегодняшним днём.
    let write_tasks = |d: &Path, pages: &[i64]| {
        let parts: Vec<String> = pages
            .iter()
            .map(|n| format!(r#"{{"updateTime":"0001-01-01T00:00:00","page":{n}}}"#))
            .collect();
        std::fs::create_dir_all(d.join("temp")).unwrap();
        std::fs::write(
            d.join("temp/selezen_taskParse.json"),
            format!("[{}]", parts.join(",")),
        )
        .unwrap();
    };
    let unsorted = tmp_in(&work, "unsorted");
    write_tasks(&unsorted, &[3, 2, 1]);
    go!(
        "latest_unsorted",
        &setup(config(&host), &db, &unsorted),
        "parselatest",
        "pages=1"
    );
    assert_eq!(tasks_file(&unsorted), want["unsortedTasks"]);
    let empty_page = tmp_in(&work, "empty_page");
    write_tasks(&empty_page, &[3]);
    go!(
        "latest_empty",
        &setup(config(&host), &db, &empty_page),
        "parselatest",
        "pages=0"
    );
    assert_eq!(tasks_file(&empty_page), want["emptyPageTasks"]);

    for (name, reply) in want["replies"].as_object().unwrap() {
        assert_eq!(replies.get(name), Some(reply), "reply {name}");
    }
    assert_eq!(replies.len(), want["replies"].as_object().unwrap().len());
    for (name, reqs) in want["requests"].as_object().unwrap() {
        assert_eq!(requests.get(name), Some(reqs), "requests {name}");
    }
    assert_eq!(json!(site.lock().unwrap().forms), want["forms"]);
    assert_eq!(Value::Object(sessions), want["sessions"]);

    let got = dump(&db, &host, start);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }
}

/// Пауза — между страницами `parse` и перед каждой страницей
/// `parselatest` и `parsealltask`, как в Go. Эталон идёт без пауз.
#[tokio::test(flavor = "multi_thread")]
async fn delays_between_pages() {
    let site = Arc::new(Mutex::new(Site {
        pager: 7,
        maint: "4",
        cfg_cookie: true,
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&host);
    cfg.trackers.selezen.cookie = "PHPSESSID=cfg".into();
    cfg.trackers.selezen.parse_delay = 500;
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    // Задачи — страницы 1 и 2.
    std::fs::create_dir_all(root.path().join("temp")).unwrap();
    std::fs::write(
        root.path().join("temp/selezen_taskParse.json"),
        r#"[{"updateTime":"0001-01-01T00:00:00","page":1},{"updateTime":"0001-01-01T00:00:00","page":2}]"#,
    )
    .unwrap();
    let run = setup(cfg, &db, root.path());
    let log = site.lock().unwrap().pauses.clone();
    run.cron.ctx().record_pauses(log.clone());
    let (one, two, three) = (
        "/relizy-ot-selezen/",
        "/relizy-ot-selezen/page/2/",
        "/relizy-ot-selezen/page/3/",
    );
    let pause = "pause 500";
    for (op, query, want) in [
        // Одна страница — без паузы, три — две паузы.
        ("parse", "", &[one][..]),
        (
            "parse",
            "parseFrom=1&parseTo=3",
            &[one, pause, two, pause, three],
        ),
        // В задачах пауза перед каждой страницей.
        ("parselatest", "pages=1", &[pause, one]),
        ("parsealltask", "force=true", &[pause, one, pause, two]),
    ] {
        let reply = call(&run, op, query, &host).await;
        assert_eq!(reply["code"], 200, "{op}: {reply}");
        let got = pages_and_pauses(log.take(), |l| [one, two, three].contains(&l));
        assert_eq!(got, want, "{op}?{query}");
    }
}

#[test]
fn golden_covers_the_edges() {
    // Сверка выше что-то доказывает, только если эталон держит раздачи обоих
    // адресов одного номера, год 0000, мультфильм и сериал, и раздачи без
    // magnet в базу не попали.
    let value = golden();
    let rows: Vec<&Value> = value["buckets"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|b| b.as_object().unwrap().values())
        .collect();
    let has = |f: &dyn Fn(&Value) -> bool| rows.iter().any(|r| f(r));
    let url = |r: &Value| r["url"].as_str().unwrap().to_string();
    assert_eq!(
        rows.iter().filter(|r| url(r).contains("/12962-")).count(),
        2
    );
    assert!(has(&|r| r["createTime"] == "0000-01-01T00:00:00Z"));
    assert!(has(&|r| r["types"] == json!(["multfilm"])));
    assert!(has(&|r| r["types"] == json!(["serial"])));
    // Оба шаблона имени подходят — берётся «Имя / … / Оригинал (ГГГГ)».
    assert!(has(&|r| r["name"] == "Два года" && r["relased"] == 2021));
    for gone in [
        "/20011-", "/20017-", "/20019-", "/20021-", "/20023-", "/20101-", "/20102-", "/20104-",
    ] {
        assert!(!has(&|r| url(r).contains(gone)), "{gone}");
    }
    assert!(rows.iter().all(|r| {
        r["magnet"]
            .as_str()
            .unwrap()
            .starts_with("magnet:?xt=urn:btih:")
    }));
    // magnet разэкранируется дважды (`matchDecode`, затем
    // `html.UnescapeString`): `&amp;amp;` на странице 20103 — тоже `&`.
    assert!(
        rows.iter()
            .all(|r| !r["magnet"].as_str().unwrap().contains("&amp;"))
    );
    assert!(has(&|r| r["url"].as_str().unwrap().contains("/20103-")));
}
