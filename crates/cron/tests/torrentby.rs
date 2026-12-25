//! torrentby: все четыре операции `/cron/torrentby/*` против поддельного
//! трекера и сверка с настоящим парсером jacred-go
//! (`tests/golden/torrentby.json`, `tools/cron-golden`): ответы, тело
//! `updatetasksparse`, форма входа, база, а также прогоны с отвергнутым входом
//! и без логина.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend, domain_from_host};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, GoTime, gotime};

#[path = "support/voices.rs"]
mod voices;

const CATEGORIES: [&str; 9] = [
    "films", "movies", "serials", "series", "tv", "humor", "cartoons", "anime", "sport",
];

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/torrentby")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

fn golden() -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/torrentby.json");
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

/// Зона, в которой генератор эталона читает даты списка (`time.Local`).
fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local torrent.by must not need the browser");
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

impl Site {
    /// Входы с прошлого вызова и тело последнего.
    fn take(&mut self) -> (usize, String) {
        let r = (self.logins, std::mem::take(&mut self.login_body));
        self.logins = 0;
        r
    }
}

type Shared = Arc<Mutex<Site>>;

fn authed(h: &HeaderMap) -> bool {
    let cookies: Vec<String> = h
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .map(|c| c.trim().to_string())
        .collect();
    cookies.iter().any(|c| c == "uid=42") && cookies.iter().any(|c| c == "pass=stub")
}

/// Тот же сайт, что у `torrentbySite` в tools/cron-golden/torrentby.go.
async fn serve_site(site: Shared) -> String {
    async fn handle(
        State(s): State<Shared>,
        method: Method,
        uri: Uri,
        h: HeaderMap,
        body: String,
    ) -> Response {
        if uri.path().starts_with("/login/") {
            let mut st = s.lock().unwrap();
            st.logins += 1;
            st.login_body = body.clone();
            let form = parse_query(&body);
            if method == Method::POST
                && form.get("username") == "stub-user"
                && form.get("password") == "stub pass&="
            {
                let mut h = HeaderMap::new();
                h.append(header::SET_COOKIE, "uid=42; Path=/".parse().unwrap());
                h.append(header::SET_COOKIE, "pass=stub; Path=/".parse().unwrap());
                h.insert(header::LOCATION, "/".parse().unwrap());
                return (StatusCode::FOUND, h).into_response();
            }
            return StatusCode::OK.into_response();
        }
        let cat = uri.path().trim_matches('/');
        let Some(idx) = CATEGORIES
            .iter()
            .position(|c| *c == cat && uri.path() == format!("/{cat}/"))
        else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let q = parse_query(uri.query().unwrap_or(""));
        let page = q.get("page");
        let rows = fixture("synthetic_rows.html").replace('@', &idx.to_string());
        let header = r#"<html><a href="/login/">Вход</a>"#;
        let mut body = match page.as_ref() {
            "" | "0" if cat == "films" => fixture("films_guest.html") + &rows,
            "" | "0" => format!(r#"{header}{rows}<a href="?page=1">2</a></html>"#),
            "10" if cat == "films" => format!(
                r#"{header}<a href="?page=5"><span class="circle_page">...</span></a> <a href="?page=11">12</a> <a href="?page=12"><span class="circle_page">...</span></a></html>"#
            ),
            _ => format!("{header}</html>"),
        };
        if authed(&h) {
            body = body.replacen("/login/", "/logout/", 1);
        }
        Html(body).into_response()
    }
    let app = axum::Router::new().fallback(handle).with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str, user: &str, password: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.torrent_by.host = host.into();
    cfg.trackers.torrent_by.alias = String::new();
    cfg.trackers.torrent_by.login.u = user.into();
    cfg.trackers.torrent_by.login.p = password.into();
    cfg.trackers.torrent_by.parse_delay = 0;
    cfg
}

/// Парсер над базой `db`; куки и задачи — в `data`. `saved_cookie` кладётся в
/// хранилище до запуска, как сессия прошлого запуска.
fn setup(
    cfg: ulov_config::Config,
    db: Arc<Db>,
    data: &Path,
    saved_cookie: Option<&str>,
) -> Arc<Cron> {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    if let Some(c) = saved_cookie {
        let domain = domain_from_host(&cfg.trackers.torrent_by.host);
        fetcher.sessions().save_auth(&domain, c);
    }
    let cron = Cron::new(cfg, db, fetcher, data);
    cron.ctx().set_local_zone(golden_zone());
    cron
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    (dir, data)
}

async fn run(cron: &Cron, op: &str, query: &str) -> ulov_cron::Reply {
    cron.run("torrentby", op, &parse_query(query))
        .await
        .unwrap()
}

/// Бакеты базы в виде эталона: адрес сервера — http://HOST, «сейчас» и
/// «сутки назад» замаскированы, голоса и языки отсортированы.
fn dump(db: &Arc<Db>, host: &str, start: GoTime) -> serde_json::Map<String, Value> {
    db.save_changes_to_file_now().unwrap();
    let day = start.unix_nanos() - 86_400 * 1_000_000_000;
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
            {
                let n = t.unix_nanos();
                if t >= start {
                    row["createTime"] = json!("<now>");
                } else if n >= day && n < day + 3_600 * 1_000_000_000 {
                    row["createTime"] = json!("<yesterday>");
                }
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

fn without_text(body: &Value) -> Value {
    let mut b = body.clone();
    b.as_object_mut().unwrap().remove("text");
    b
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("torrentby", &mut want);
    let site = Shared::default();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    // Сохранённая кука, которую сервер уже не знает: первая же страница
    // гостевая, и сессия восстанавливается посреди обхода.
    let cron = setup(cfg, db.clone(), &data, Some("uid=1; pass=dead"));
    let start = GoTime::now();

    for run_name in ["first", "second"] {
        let r = run(&cron, "parse", "").await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(without_text(&r.body), want[run_name], "{run_name}");
        let w = &want[run_name];
        assert_eq!(
            r.body["text"],
            format!(
                "fetched={} +{} ~{} ={} failed={}",
                w["fetched"], w["added"], w["updated"], w["skipped"], w["failed"]
            )
        );
    }
    let r = run(&cron, "updatetasksparse", "").await;
    assert_eq!(r.raw.as_deref(), want["updatetasksparse"].as_str());
    let r = run(&cron, "parselatest", "pages=1").await;
    assert_eq!(r.body, json!({"status": "ok", "text": want["parselatest"]}));
    let r = run(&cron, "parsealltask", "").await;
    assert_eq!(
        r.body,
        json!({"status": "ok", "text": want["parsealltask"]})
    );
    let (logins, body) = site.lock().unwrap().take();
    assert_eq!(
        logins as u64,
        want["logins"].as_u64().unwrap(),
        "one login for the whole run"
    );
    assert_eq!(body, want["loginBody"].as_str().unwrap());

    // Цикл закрыт: каждая страница задач пройдена в нём.
    let cycle: Value = serde_json::from_slice(
        &std::fs::read(data.join("temp/torrentby_parseAllCycle.json")).unwrap(),
    )
    .unwrap();
    let tasks: Value =
        serde_json::from_slice(&std::fs::read(data.join("temp/torrentby_taskParse.json")).unwrap())
            .unwrap();
    for (cat, list) in tasks.as_object().unwrap() {
        for t in list.as_array().unwrap() {
            assert_eq!(t["parseAllCycleId"], cycle["cycleId"], "{cat} {t}");
        }
    }

    let got = dump(&db, &host, start);
    let want_buckets = want["buckets"].as_object().unwrap();
    assert_eq!(got.len(), want_buckets.len());
    for (key, rows) in want_buckets {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }

    // Вход отвергнут: обход идёт гостем по той же базе, второй попытки нет.
    let (_rdir, rdata) = tmp();
    let refused = setup(
        config(&host, "stub-user", "wrong"),
        db.clone(),
        &rdata,
        None,
    );
    let r = run(&refused, "parse", "").await;
    assert_eq!(without_text(&r.body), want["refused"]["result"]);
    assert_eq!(
        site.lock().unwrap().take().0 as u64,
        want["refused"]["logins"].as_u64().unwrap()
    );

    // Логин не настроен: гостевой режим, вход не пробуется.
    let (_gdir, gdata) = tmp();
    let guest = setup(config(&host, "", ""), db.clone(), &gdata, None);
    let r = run(&guest, "parse", "").await;
    assert_eq!(without_text(&r.body), want["guest"]["result"]);
    assert_eq!(
        site.lock().unwrap().take().0 as u64,
        want["guest"]["logins"].as_u64().unwrap()
    );

    // Кука сессии сохраняется для следующего запуска, и он не входит заново.
    cron.ctx().fetcher.sessions().flush();
    let again = setup(
        config(&host, "stub-user", "stub pass&="),
        db.clone(),
        &data,
        None,
    );
    let r = run(&again, "parselatest", "pages=1").await;
    assert_eq!(r.body, json!({"status": "ok", "text": want["parselatest"]}));
    assert_eq!(site.lock().unwrap().take().0, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn statuses_without_a_crawl() {
    let site = Shared::default();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg, db, &data, None);

    let mut cfg = cron.ctx().config().as_ref().clone();
    cfg.disable_trackers = vec!["TorrentBy".into()];
    cron.update_config(cfg.clone());
    let r = run(&cron, "parse", "").await;
    assert_eq!(
        r.body,
        json!({"status": "disabled", "fetched": 0, "added": 0, "updated": 0, "skipped": 0,
               "failed": 0, "by_category": null, "text": "fetched=0 +0 ~0 =0 failed=0"})
    );

    cfg.disable_trackers.clear();
    cfg.trackers.torrent_by.host = String::new();
    cron.update_config(cfg);
    let r = run(&cron, "parse", "").await;
    assert_eq!(r.body["status"], "config missing");
    assert_eq!(site.lock().unwrap().logins, 0);
}

/// Пустая страница посреди раздела ничего не обрывает: так и есть на сайте
/// (см. комментарий к `max_page`). `updatetasksparse` строит задачи до конца
/// пейджера, `parsealltask` засчитывает пустую страницу пройденной с первого
/// раза, не тратя бюджет неудач, и записывает раздачи со страниц за ней.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_page_does_not_end_the_section() {
    // Раздел series: раздачи на страницах 0, 2 и 4, пейджер — до страницы 5.
    // Страница 5 — как за настоящим концом раздела: без таблицы вовсе.
    async fn site(uri: Uri) -> Html<String> {
        if uri.path() != "/series/" {
            return Html("<html></html>".into());
        }
        let page = parse_query(uri.query().unwrap_or("")).get("page");
        let n: u32 = page.parse().unwrap_or(0);
        if n == 5 {
            return Html("<html></html>".into());
        }
        let row = if n.is_multiple_of(2) {
            format!(
                r#"<tr class="ttable_col1"><td>2024-05-01</td><td><a href="magnet:?xt=urn:btih:{n:040}">m</a><a name="search_select" style="" href="/90{n}/x">Сериал {n} / Show {n} [S01] (2024)</a></td><td style="white-space:nowrap;">1 GB</td><td><font color="green">&uarr; 1</font><font color="red">&darr; 1</font></td></tr>"#
            )
        } else {
            String::new()
        };
        Html(format!(
            r#"<html><table class="ttable_headinner"><tr><th>Размер</th></tr>{row}</table>Страницы: <a href="?page=5"><span class="circle_page">6</span></a></html>"#
        ))
    }
    let app = axum::Router::new().fallback(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (_dir, data) = tmp();
    let cfg = config(&host, "", "");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg, db.clone(), &data, None);
    let read = |name: &str| -> Value {
        serde_json::from_slice(&std::fs::read(data.join("temp").join(name)).unwrap()).unwrap()
    };

    run(&cron, "updatetasksparse", "").await;
    let never = |n: i64| json!({"updateTime": "0001-01-01T00:00:00", "page": n});
    let want: Value = (0..=5).map(never).collect();
    assert_eq!(read("torrentby_taskParse.json")["series"], want);

    let r = run(&cron, "parsealltask", "").await;
    assert_eq!(r.body, json!({"status": "ok", "text": "ok"}));
    let cycle = read("torrentby_parseAllCycle.json");
    let done = read("torrentby_taskParse.json");
    for (n, task) in done["series"].as_array().unwrap().iter().enumerate() {
        assert_eq!(task["page"], json!(n));
        assert_eq!(task["parseAllCycleId"], cycle["cycleId"], "{task}");
        assert_eq!(task.get("parseAllFailCount"), None, "{task}");
        assert_ne!(task["updateTime"], "0001-01-01T00:00:00", "{task}");
    }
    let mut urls: Vec<String> = db
        .master_entries()
        .into_keys()
        .flat_map(|key| db.open_read(&key).unwrap().into_keys())
        .collect();
    urls.sort();
    let want: Vec<String> = [0, 2, 4].map(|n| format!("{host}/90{n}/x")).into();
    assert_eq!(urls, want);

    // Отметки страниц за пустой следующий `updatetasksparse` не трогает.
    run(&cron, "updatetasksparse", "").await;
    assert_eq!(read("torrentby_taskParse.json"), done);
}
