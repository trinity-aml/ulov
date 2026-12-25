//! megapeer: `/cron/megapeer/parse` против поддельного `browse.php`
//! (синтетика в CP1251) и сверка с настоящим Go-парсером
//! (`tests/golden/megapeer.json`, `tools/cron-golden/megapeer.go`): ответы,
//! запросы и число пауз по прогонам, пустые страницы в `Data/temp`, сессия
//! браузера после сброса, журнал, база и время бакетов в индексе.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, name_to_hash};

fn fixture(name: &str, host: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/megapeer")
        .join(name);
    let raw = std::fs::read(path).ok()?;
    // %HOST% — ASCII, в CP1251 те же байты.
    let text: String = raw.iter().map(|&b| b as char).collect();
    Some(
        text.replace("%HOST%", host)
            .chars()
            .map(|c| c as u8)
            .collect(),
    )
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/megapeer.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("megapeer must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `megapeerSite` генератора.
#[derive(Default)]
struct Site {
    host: String,
    phase: &'static str,
    attempts: BTreeMap<String, usize>,
    requests: Vec<Value>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
}

type Shared = Arc<Mutex<Site>>;

/// Заголовки, которые сверяются (`megapeerHeaders`).
const HEADERS: [&str; 12] = [
    "Accept",
    "Accept-Language",
    "Cookie",
    "Dnt",
    "Pragma",
    "Referer",
    "Sec-Fetch-Dest",
    "Sec-Fetch-Mode",
    "Sec-Fetch-Site",
    "Sec-Fetch-User",
    "Upgrade-Insecure-Requests",
    "User-Agent",
];

fn send(status: StatusCode, body: impl Into<Vec<u8>>) -> Response {
    (
        status,
        [("content-type", "text/html; charset=windows-1251")],
        body.into(),
    )
        .into_response()
}

fn cp1251(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| match c {
            'а'..='я' => (c as u32 - 'а' as u32 + 0xE0) as u8,
            'А'..='Я' => (c as u32 - 'А' as u32 + 0xC0) as u8,
            c if c.is_ascii() => c as u8,
            _ => panic!("cp1251: {c}"),
        })
        .collect()
}

/// Номер раздачи из `/torrent/<номер>/…` (и `/mp/torrent/…`).
fn torrent_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/mp").unwrap_or(path);
    let rest = rest.strip_prefix("/torrent/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
}

async fn handle(State(site): State<Shared>, uri: Uri, headers: HeaderMap) -> Response {
    let target = uri.path_and_query().unwrap().as_str().to_string();
    let mut req = serde_json::Map::new();
    req.insert("uri".into(), json!(target));
    for h in HEADERS {
        let v = headers
            .get(h)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        req.insert(h.to_ascii_lowercase(), json!(v));
    }
    let (mut phase, attempt, held, host) = {
        let mut s = site.lock().unwrap();
        s.requests.push(Value::Object(req));
        let n = s.attempts.entry(target.clone()).or_default();
        *n += 1;
        let attempt = *n;
        (s.phase, attempt, s.held.clone(), s.host.clone())
    };
    if phase == "hold" {
        let (held, release) = held.unwrap();
        held.notify_one();
        release.notified().await;
        phase = "normal";
    }
    if uri.path() == "/browse.php" {
        let q = parse_query(uri.query().unwrap_or(""));
        let (cat, page) = (q.get("cat"), q.get("page"));
        if phase == "invalid" && cat == "55" {
            return send(StatusCode::SERVICE_UNAVAILABLE, "<html>id=\"logo\"</html>");
        }
        if phase == "invalid" && cat == "57" {
            return send(StatusCode::OK, cp1251("<html>Подождите</html>"));
        }
        if phase == "broken" && cat == "5" {
            // Ещё одна пустая страница раздела, у которого пустая страница
            // уже записана: пишется и она.
            return send(
                StatusCode::OK,
                cp1251(r#"<html><div id="logo"></div><p>Пусто снова</p></html>"#),
            );
        }
        if phase == "empty" && cat == "76" {
            return send(
                StatusCode::OK,
                cp1251(r#"<html><div id="logo"></div><p>Пусто</p></html>"#),
            );
        }
        if cat == "79" && page == "0" && attempt == 1 {
            return send(StatusCode::OK, cp1251("<html>Проверка браузера</html>"));
        }
        if cat == "6" && page == "0" && attempt == 1 {
            return send(
                StatusCode::TOO_MANY_REQUESTS,
                r#"<html><div id="logo"></div></html>"#,
            );
        }
        let body = (phase == "changed" || phase == "broken")
            .then(|| fixture(&format!("{phase}_{cat}_{page}.html"), &host))
            .flatten()
            .or_else(|| fixture(&format!("browse_{cat}_{page}.html"), &host))
            .unwrap_or_else(|| {
                // Пустая страница, уже записанная раньше, не переписывается.
                let again = if phase == "broken" { " снова" } else { "" };
                cp1251(&format!(
                    r#"<html><div id="logo"></div><p>Ничего не найдено{again}</p></html>"#
                ))
            });
        return send(StatusCode::OK, body);
    }
    let Some(id) = torrent_id(uri.path()) else {
        return (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    };
    let mut hash = format!("{id:0>40}");
    if phase == "changed" {
        hash.replace_range(0..1, "c");
    }
    let magnet = format!(
        r#"<a href="magnet:?xt=urn:btih:{hash}&amp;dn={id}&amp;tr=http%3A%2F%2Ft.example%2Fann">magnet</a>"#
    );
    match id.as_str() {
        "80104" => send(StatusCode::NOT_FOUND, magnet),
        "80105" => send(StatusCode::OK, cp1251("<html>Раздача удалена</html>")),
        // dn кириллицей в CP1251: страница раздачи перекодируется.
        "80106" => send(
            StatusCode::OK,
            cp1251(&format!(
                r#"<A HREF="MAGNET:?xt=urn:btih:{hash}&amp;dn=Шестой">m</A>"#
            )),
        ),
        "80107" => send(
            StatusCode::OK,
            format!(r#"<a href="magnet:xt=urn:btih:{hash}">m</a>"#),
        ),
        "80108" => send(StatusCode::INTERNAL_SERVER_ERROR, magnet),
        _ => {
            let mut body = cp1251("<html><h1>Раздача</h1>");
            body.extend_from_slice(magnet.as_bytes());
            body.extend_from_slice(b"</html>");
            send(StatusCode::OK, body)
        }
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
    let ts = &mut cfg.trackers.megapeer;
    ts.host = host.into();
    ts.cookie = "uid=7; pass=fake".into();
    ts.log = true;
    cfg.log_parsers = true;
    cfg
}

fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> (Arc<Cron>, Arc<Fetcher>) {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db.clone(), fetcher.clone(), data);
    cron.ctx().skip_fixed_pauses();
    cron.ctx()
        .set_local_zone(jiff::tz::TimeZone::get("Asia/Jerusalem").unwrap());
    (cron, fetcher)
}

/// Ответ маршрута, как `megapeerReply` генератора: код и тело.
async fn reply(cron: &Cron, query: &str) -> Value {
    let r = cron
        .run("megapeer", "parse", &parse_query(query))
        .await
        .unwrap();
    let mut body = r.body;
    body["code"] = json!(r.status);
    body
}

fn mask_time(v: &str, start: GoTime) -> Value {
    match gotime::parse_rfc3339_strict(v) {
        Some(t) if t >= start => json!("<now>"),
        _ => json!(v),
    }
}

/// Бакеты и индекс, как дамп генератора.
fn dump(db: &Arc<Db>, start: GoTime) -> (Value, Value) {
    db.save_changes_to_file_now().unwrap();
    let mut buckets = serde_json::Map::new();
    let mut index = serde_json::Map::new();
    for (key, info) in db.master_entries() {
        let when = gotime::format_rfc3339_nano(info.update_time);
        index.insert(key.clone(), mask_time(&when, start));
        let b = db.open_read_no_cache(&key).unwrap();
        let mut rows: serde_json::Map<String, Value> =
            serde_json::from_value(serde_json::to_value(&b).unwrap()).unwrap();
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

/// Файл сессии домена 127.0.0.1 без времени (`megapeerSession`).
fn session(work: &Path) -> Value {
    let Ok(raw) = std::fs::read(work.join("cookie/127.0.0.1.json")) else {
        return json!("missing");
    };
    let mut v: Value = serde_json::from_slice(&raw).unwrap();
    for k in ["flare_obtained", "updated", "saved"] {
        if v.get(k).is_some() {
            v[k] = json!("<time>");
        }
    }
    v
}

/// Сессия браузера (куки и UA) в `cookie/<домен>.json`, как `seedFlare`.
fn seed_flare(work: &Path, domain: &str, cookie: &str, ua: &str) {
    let v = json!({
        "domain": domain,
        "flare_cookie": cookie,
        "flare_user_agent": ua,
        "flare_obtained": GoTime::now().unix_nanos() / 1_000_000_000,
    });
    std::fs::create_dir_all(work.join("cookie")).unwrap();
    std::fs::write(
        work.join(format!("cookie/{domain}.json")),
        serde_json::to_vec(&v).unwrap(),
    )
    .unwrap();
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
    let db = Arc::new(Db::new(cfg.clone(), &work));
    let (cron, _) = setup(cfg.clone(), &db, &work);
    assert!(cron.has_route("megapeer", "parse"));
    for op in ["parselatest", "parsealltask", "updatetasksparse"] {
        assert!(!cron.has_route("megapeer", op), "{op}");
        assert!(
            cron.run("megapeer", op, &parse_query("")).await.is_none(),
            "{op}"
        );
    }
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let mut pauses = serde_json::Map::new();
    let set_phase = |p: &'static str| {
        let mut s = site.lock().unwrap();
        s.phase = p;
        s.attempts.clear();
    };
    let take = || Value::Array(std::mem::take(&mut site.lock().unwrap().requests));
    macro_rules! run {
        ($name:expr, $phase:expr, $cron:expr, $query:expr) => {{
            set_phase($phase);
            let c = $cron;
            let r = reply(&c, $query).await;
            got.insert($name.to_string(), r);
            requests.insert($name.to_string(), take());
            pauses.insert(
                $name.to_string(),
                json!(c.ctx().take_skipped_pauses().len()),
            );
        }};
    }

    run!("first", "normal", cron.clone(), "maxpage=1");
    run!("pages", "normal", cron.clone(), "maxpage=3");
    run!("repeat", "normal", cron.clone(), "maxpage=0");

    let edit = |name: &str, original: &str, url: &str, fields: &[(&str, Value)]| {
        let key = name_to_hash(name, original);
        let mut b = db.open_read(&key).unwrap();
        let url = format!("{host}{url}");
        let mut row = b[&url].as_deref().unwrap().clone();
        for (k, v) in fields {
            row.insert((*k).into(), v.clone());
        }
        b.insert(url, Some(row.into()));
        db.save_bucket(&key, b, GoTime::now());
    };
    // Пробел в конце названия: после обрезки оно то же, magnet не качается.
    edit(
        "Третий",
        "",
        "/torrent/80103",
        &[("title", json!("Третий (2022) [Расширенная] "))],
    );
    // magnet из пробелов: качается снова.
    edit("Фильм", "", "/torrent/79101", &[("magnet", json!("  "))]);
    run!("changed", "changed", cron.clone(), "");

    // Хост сменился (список — через alias): записи находятся по номеру и
    // переезжают на новый адрес.
    let mut moved = config(&format!(" {host}/mp"));
    moved.trackers.megapeer.alias = format!(" {host}/ ");
    run!("moved", "normal", setup(moved, &db, &work).0, "");

    // Годная страница без раздач (раздел 76) сессию браузера не трогает.
    seed_flare(&work, "127.0.0.1", "cf_clearance=abc", "Mozilla/5.0 seeded");
    let (empty, fetcher) = setup(cfg.clone(), &db, &work);
    run!("empty", "empty", empty, "");
    fetcher.sessions().flush();
    got.insert("session_after_empty".into(), session(&work));

    // Ни одной годной страницы в разделах 55 (503) и 57 (без id="logo"):
    // сессия браузера домена сбрасывается.
    let (invalid, fetcher) = setup(cfg.clone(), &db, &work);
    run!("invalid", "invalid", invalid, "");
    fetcher.sessions().flush();
    got.insert("session_after_invalid".into(), session(&work));

    // Бакет «Сломанный / Broken» не читается (на его месте каталог, а в кэше
    // его нет): раздел 80 обрывается, и записи его страницы — тоже.
    std::fs::create_dir_all(db.path_db(&name_to_hash("Сломанный", "Broken"))).unwrap();
    run!("broken", "broken", cron.clone(), "maxpage=3");

    // Лишний тип у записи, бакет которой пишется из-за соседней (у 80101
    // другие сиды): заменяется на месте.
    edit(
        "Первый",
        "First",
        "/torrent/80112",
        &[("types", json!(["movie", "serial"]))],
    );
    edit("Первый", "First", "/torrent/80101", &[("sid", json!(99))]);
    // Старые даты: список даёт createTime новее, updateTime остаётся, и он —
    // время бакета.
    edit(
        "Сериал четыре",
        "",
        "/torrent/6104",
        &[
            ("createTime", json!("2001-01-01T00:00:00Z")),
            ("updateTime", json!("2002-01-01T00:00:00Z")),
        ],
    );

    // Второй прогон, пока первый ждёт ответа: «work».
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = site.lock().unwrap();
        s.held = Some((held.clone(), release.clone()));
        s.phase = "hold";
        s.attempts.clear();
    }
    let first = {
        let cron = cron.clone();
        tokio::spawn(async move { reply(&cron, "").await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&cron, "").await);
    {
        let mut s = site.lock().unwrap();
        s.phase = "normal";
    }
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    requests.insert("held".into(), take());
    pauses.insert("held".into(), json!(cron.ctx().take_skipped_pauses().len()));

    let mut disabled = config(&host);
    disabled.disable_trackers = vec!["rutor".into(), " MegaPeer ".into()];
    run!("disabled", "normal", setup(disabled, &db, &work).0, "");
    run!("conf", "normal", setup(config("  "), &db, &work).0, "");
    run!(
        "refused",
        "normal",
        setup(config("http://127.0.0.1:1"), &db, &work).0,
        ""
    );

    let log = std::fs::read_to_string(work.join("log/megapeer.log")).unwrap();
    let mut lines: Vec<String> = log
        .trim()
        .split('\n')
        .map(|l| l.split_once(" | ").map_or(l, |(_, rest)| rest).to_string())
        .collect();
    lines.sort();
    let mut dumps = serde_json::Map::new();
    for e in std::fs::read_dir(work.join("temp")).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("megapeer-empty-") {
            dumps.insert(name, json!(std::fs::read_to_string(e.path()).unwrap()));
        }
    }
    got.insert("requests".into(), Value::Object(requests));
    got.insert("pauses".into(), Value::Object(pauses));
    got.insert("log".into(), json!(lines));
    got.insert("dumps".into(), Value::Object(dumps));
    let (buckets, index) = dump(&db, start);
    got.insert("buckets".into(), buckets);
    got.insert("index".into(), index);
    let got: Value =
        serde_json::from_str(&Value::Object(got).to_string().replace(&host, "http://HOST"))
            .unwrap();

    let (want, got) = (want.as_object().unwrap(), got.as_object().unwrap());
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

/// Паузы 30, 60 и 90 с по кругу — перед каждой попыткой страницы списка
/// (и первой), счётчик продолжается из прогона в прогон; перед страницами
/// раздач пауз нет.
#[tokio::test(flavor = "multi_thread")]
async fn pauses_cycle_before_every_attempt() {
    let site: Shared = Arc::new(Mutex::new(Site {
        phase: "normal",
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let (cron, _) = setup(cfg, &db, root.path());
    let secs = |v: Vec<Duration>| v.iter().map(Duration::as_secs).collect::<Vec<_>>();
    reply(&cron, "").await;
    // 7 разделов и по повтору у 79 и 6.
    assert_eq!(
        secs(cron.ctx().take_skipped_pauses()),
        [30, 60, 90, 30, 60, 90, 30, 60, 90]
    );
    site.lock().unwrap().attempts.clear();
    reply(&cron, "").await;
    assert_eq!(
        secs(cron.ctx().take_skipped_pauses()),
        [30, 60, 90, 30, 60, 90, 30, 60, 90]
    );
    site.lock().unwrap().attempts.clear();
    site.lock().unwrap().phase = "invalid";
    reply(&cron, "").await;
    // 55 — одна попытка (503), 57 — три.
    assert_eq!(
        secs(cron.ctx().take_skipped_pauses()),
        [30, 60, 90, 30, 60, 90, 30, 60, 90, 30, 60]
    );
}
