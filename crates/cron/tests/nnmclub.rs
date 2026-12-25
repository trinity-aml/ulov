//! nnmclub: все четыре операции `/cron/nnmclub/*` против поддельного портала
//! и сверка с настоящим парсером jacred-go (`tests/golden/nnmclub.json`,
//! `tools/cron-golden`): ответы, тело `updatetasksparse`, ошибка `parse` на
//! второй странице, число запросов страниц, база; прогоны с мёртвой кукой из
//! конфига и без логина. Вход через браузер эталон не покрывает (Go запустил
//! бы настоящий Chrome) — он в `src/nnmclub_tests.rs`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend, domain_from_host};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, GoTime, gotime};

#[path = "support/voices.rs"]
mod voices;

const CATEGORIES: [&str; 10] = ["10", "13", "6", "4", "3", "22", "23", "1", "7", "11"];

/// Последняя страница в пейджере раздела; 0 — пейджера нет.
fn pager_max(cat: &str) -> u32 {
    match cat {
        "10" => 2,
        "6" | "23" => 0,
        "11" => 9999,
        _ => 1,
    }
}

const PLANTED_TASKS: &str = r#"{"11":[{"updateTime":"0001-01-01T00:00:00","page":450}],"4":[{"updateTime":"0001-01-01T00:00:00","page":5}],"6":[{"updateTime":"0001-01-01T00:00:00","page":450}]}"#;

/// «След.» в CP1251.
const NEXT: &[u8] = b"\xd1\xeb\xe5\xe4.";

fn fixture(name: &str) -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nnmclub")
        .join(name);
    std::fs::read(p).unwrap()
}

fn golden() -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/nnmclub.json");
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

/// Зона, в которой генератор эталона читает даты списка (`time.Local`).
fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

/// Первое вхождение `from` в `b` заменено на `to`.
fn replace_once(b: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    match b.windows(from.len()).position(|w| w == from) {
        Some(i) => [&b[..i], to, &b[i + from.len()..]].concat(),
        None => b.to_vec(),
    }
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local portal must not need the browser");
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
    pages: usize,
}

impl Site {
    /// Входы и запросы страниц с прошлого вызова.
    fn take(&mut self) -> (usize, usize) {
        let r = (self.logins, self.pages);
        *self = Site::default();
        r
    }
}

type Shared = Arc<Mutex<Site>>;

fn authed(h: &HeaderMap) -> bool {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .any(|c| c.trim() == "phpbb2mysql_4_sid=stub")
}

fn pager(cat: &str) -> Vec<u8> {
    let n = pager_max(cat);
    if n == 0 {
        return Vec::new();
    }
    [
        format!(
            r#"<a href="portal.php?c={cat}&amp;start=0#pagestart">1</a>&nbsp;&nbsp;<a href="portal.php?c={cat}&amp;start={}#pagestart">{n}</a>&nbsp;&nbsp;<a href="portal.php?c={cat}&amp;start=25#pagestart">"#,
            n * 25
        )
        .as_bytes(),
        NEXT,
        b"</a>",
    ]
    .concat()
}

fn short_page(cat: &str, rows: &[u8]) -> Vec<u8> {
    [
        &br#"<html><head><title>Portal :: NNM-Club</title></head><body><form action="login.php" method="post"><input type="text" name="username"></form><table><tr><td valign="top" width="80%">"#[..],
        rows,
        br#"<div class="paginport nav">"#,
        &pager(cat),
        b"</div></td></tr></table></body></html>",
    ]
    .concat()
}

/// Тот же сайт, что у `nnmclubSite` в tools/cron-golden/nnmclub.go.
async fn serve_site(site: Shared) -> String {
    async fn handle(
        axum::extract::State(s): axum::extract::State<Shared>,
        uri: Uri,
        h: HeaderMap,
    ) -> Response {
        if uri.path() == "/forum/login.php" {
            s.lock().unwrap().logins += 1;
            return StatusCode::OK.into_response();
        }
        if uri.path() != "/forum/portal.php" {
            return StatusCode::NOT_FOUND.into_response();
        }
        s.lock().unwrap().pages += 1;
        let q = parse_query(uri.query().unwrap_or(""));
        let (cat, start) = (q.get("c"), q.get("start"));
        let Some(idx) = CATEGORIES.iter().position(|c| *c == cat) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let rows: Vec<u8> = fixture("synthetic_rows.html")
            .iter()
            .flat_map(|&b| {
                if b == b'@' {
                    idx.to_string().into_bytes()
                } else {
                    vec![b]
                }
            })
            .collect();
        let nav = br#"<div class="paginport nav">"#;
        let mut body = match (start.as_ref(), cat.as_ref()) {
            ("25", "3") => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response();
            }
            ("25", "7") => b"<html><body>not an nnmclub page at all</body></html>".to_vec(),
            ("" | "0", "10") => {
                let page = replace_once(
                    &fixture("portal_c10_guest.html"),
                    nav,
                    &[&rows[..], nav].concat(),
                );
                replace_once(
                    &page,
                    b">258</a>",
                    format!(">{}</a>", pager_max(&cat)).as_bytes(),
                )
            }
            ("" | "0", _) => short_page(&cat, &rows),
            _ => short_page(&cat, b""),
        };
        if authed(&h) {
            body = replace_once(
                &body,
                br#"action="login.php""#,
                br#"href="login.php?logout=1""#,
            );
        }
        (
            [(header::CONTENT_TYPE, "text/html; charset=windows-1251")],
            body,
        )
            .into_response()
    }
    let app = axum::Router::new().fallback(handle).with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str, user: &str, password: &str, cookie: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let t = &mut cfg.trackers.nnm_club;
    t.host = host.into();
    t.alias = String::new();
    t.fetch_mode = String::new();
    t.cookie = cookie.into();
    t.login.u = user.into();
    t.login.p = password.into();
    t.parse_delay = 0;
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
        let domain = domain_from_host(&cfg.trackers.nnm_club.host);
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
    cron.run("nnmclub", op, &parse_query(query)).await.unwrap()
}

/// Бакеты базы в виде эталона: адрес сервера — http://HOST, «сейчас»
/// замаскировано, голоса и языки отсортированы.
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

/// Ответ `parse` из итога Go: без `error`.
fn counts(want: &Value) -> Value {
    let mut w = want.clone();
    w.as_object_mut().unwrap().remove("error");
    w
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("nnmclub", &mut want);
    let site = Shared::default();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::write(data.join("temp/nnmclub_taskParse.json"), PLANTED_TASKS).unwrap();
    let cfg = config(&host, "stub-user", "stub pass&=", "");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    // Сессия участника с прошлого запуска: входа нет.
    let cron = setup(
        cfg,
        db.clone(),
        &data,
        Some("phpbb2mysql_4_sid=stub; phpbb2mysql_4_data=stub"),
    );
    let start = GoTime::now();

    for run_name in ["first", "second"] {
        let r = run(&cron, "parse", "").await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(r.body, want[run_name], "{run_name}");
    }
    // Вторая страница: раздел 3 отвечает 500, обход останавливается.
    let r = run(&cron, "parse", "page=1").await;
    assert_eq!(r.status, 500);
    assert_eq!(
        r.body,
        json!({"error": want["pageOne"]["error"], "status": "error"})
    );
    let r = run(&cron, "updatetasksparse", "").await;
    assert_eq!(r.raw.as_deref(), want["updatetasksparse"].as_str());
    let r = run(&cron, "parselatest", "pages=1").await;
    assert_eq!(r.body, json!({"status": want["parselatest"]}));
    let r = run(&cron, "parsealltask", "").await;
    assert_eq!(r.body, json!({"status": want["parsealltask"]}));
    let (logins, pages) = site.lock().unwrap().take();
    assert_eq!(logins as u64, want["logins"].as_u64().unwrap());
    assert_eq!(
        pages as u64,
        want["pages"].as_u64().unwrap(),
        "page requests"
    );

    // Цикл закрыт: каждая страница задач пройдена в нём, кроме двух
    // сломанных, которые потратили по попытке.
    let cycle: Value = serde_json::from_slice(
        &std::fs::read(data.join("temp/nnmclub_parseAllCycle.json")).unwrap(),
    )
    .unwrap();
    let tasks: Value =
        serde_json::from_slice(&std::fs::read(data.join("temp/nnmclub_taskParse.json")).unwrap())
            .unwrap();
    for (cat, list) in tasks.as_object().unwrap() {
        for t in list.as_array().unwrap() {
            let broken = matches!(cat.as_str(), "3" | "7") && t["page"] == 1;
            if broken {
                assert_eq!(t["parseAllFailCount"], 1, "{cat} {t}");
                assert_eq!(t["updateTime"], "0001-01-01T00:00:00", "{cat} {t}");
            } else {
                assert_eq!(t["parseAllCycleId"], cycle["cycleId"], "{cat} {t}");
                assert_ne!(t["updateTime"], "0001-01-01T00:00:00", "{cat} {t}");
            }
        }
    }

    let got = dump(&db, &host, start);
    let want_buckets = want["buckets"].as_object().unwrap();
    assert_eq!(got.len(), want_buckets.len());
    for (key, rows) in want_buckets {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }

    // Мёртвая кука из конфига: страница гостевая, повтор один раз, входа нет.
    let (_ddir, ddata) = tmp();
    let dead = setup(
        config(&host, "stub-user", "stub pass&=", "phpbb2mysql_4_sid=dead"),
        db.clone(),
        &ddata,
        None,
    );
    let r = run(&dead, "parse", "").await;
    assert_eq!(r.body, counts(&want["dead"]["result"]));
    let (logins, pages) = site.lock().unwrap().take();
    assert_eq!(logins as u64, want["dead"]["logins"].as_u64().unwrap());
    assert_eq!(pages as u64, want["dead"]["pages"].as_u64().unwrap());

    // Логин не настроен: гостевой режим, повторов нет.
    let (_gdir, gdata) = tmp();
    let guest = setup(config(&host, "", "", ""), db.clone(), &gdata, None);
    let r = run(&guest, "parse", "").await;
    assert_eq!(r.body, counts(&want["guest"]["result"]));
    let (logins, pages) = site.lock().unwrap().take();
    assert_eq!(logins as u64, want["guest"]["logins"].as_u64().unwrap());
    assert_eq!(pages as u64, want["guest"]["pages"].as_u64().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn statuses_without_a_crawl() {
    let site = Shared::default();
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let cfg = config(&host, "stub-user", "stub pass&=", "");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg, db, &data, None);

    let mut cfg = cron.ctx().config().as_ref().clone();
    cfg.disable_trackers = vec!["NNMClub".into()];
    cron.update_config(cfg);
    let r = run(&cron, "parse", "").await;
    assert_eq!(
        r.body,
        json!({"status": "disabled", "fetched": 0, "added": 0, "updated": 0, "skipped": 0, "failed": 0})
    );
    let s = site.lock().unwrap();
    assert_eq!((s.logins, s.pages), (0, 0));
}
