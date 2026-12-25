//! anistar: `/cron/anistar/parse` против поддельного сайта (синтетика в
//! CP1251) и сверка с настоящим Go-парсером (`tests/golden/anistar.json`,
//! `tools/cron-golden/anistar.go`): ответы, запросы по прогонам, журнал,
//! база и время бакетов в индексе.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, name_to_hash};

#[path = "support/voices.rs"]
mod voices;

/// Файл фикстуры (CP1251) с адресом сайта вместо `%HOST%`.
fn fixture(name: &str, host: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/anistar")
        .join(name);
    let raw = std::fs::read(path).ok()?;
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw.as_slice();
    while let Some(i) = rest.windows(6).position(|w| w == b"%HOST%") {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(host.as_bytes());
        rest = &rest[i + 6..];
    }
    out.extend_from_slice(rest);
    Some(out)
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/anistar.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("anistar must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `anistarSite` генератора.
#[derive(Default)]
struct Site {
    host: String,
    phase: &'static str,
    requests: Vec<Value>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
}

type Shared = Arc<Mutex<Site>>;

fn header_str(h: &HeaderMap, name: header::HeaderName) -> String {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn html(status: StatusCode, body: Vec<u8>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=windows-1251")],
        body,
    )
        .into_response()
}

fn forbidden() -> Response {
    html(StatusCode::FORBIDDEN, b"<html>Forbidden</html>".to_vec())
}

fn torrent(id: &str, status: StatusCode) -> Response {
    let file = format!("anistar-{id}.mkv");
    (
        status,
        [(header::CONTENT_TYPE, "application/x-bittorrent")],
        format!(
            "d8:announce13:http://t/annc13:announce-listll13:http://t/anncel17:udp://u.example:1ee4:infod6:lengthi1e4:name{}:{file}ee",
            file.len()
        ),
    )
        .into_response()
}

async fn handle(State(site): State<Shared>, uri: Uri, headers: HeaderMap) -> Response {
    let (phase, held, host) = {
        let mut s = site.lock().unwrap();
        s.requests.push(json!({
            "uri": uri.path_and_query().unwrap().as_str(),
            "accept": header_str(&headers, header::ACCEPT),
            "referer": header_str(&headers, header::REFERER),
            "cookie": header_str(&headers, header::COOKIE),
        }));
        (s.phase, s.held.clone(), s.host.clone())
    };
    match phase {
        "forbidden" => return forbidden(),
        "hold" => {
            let (held, release) = held.unwrap();
            held.notify_one();
            release.notified().await;
            return forbidden();
        }
        _ => {}
    }
    let path = uri.path();
    if path == "/engine/gettorrent.php" {
        let id = parse_query(uri.query().unwrap_or("")).get("id");
        return match id.as_str() {
            "503" => torrent(&id, StatusCode::FORBIDDEN),
            "601" => html(
                StatusCode::NOT_FOUND,
                "<html>Нет такого торрента</html>".as_bytes().to_vec(),
            ),
            "602" => torrent(&id, StatusCode::INTERNAL_SERVER_ERROR),
            "801" => StatusCode::OK.into_response(),
            _ => torrent(&id, StatusCode::OK),
        };
    }
    let list = match path {
        "/anime/" => Some("list_anime_1.html"),
        "/anime/page/2/" => Some("list_anime_2.html"),
        "/hentai/" => Some("list_hentai_1.html"),
        "/dorams/" => Some("list_dorams_1.html"),
        // 403 с телом, которое разобралось бы: Go его отбрасывает.
        "/anime/page/3/" => {
            return html(
                StatusCode::FORBIDDEN,
                fixture("list_anime_3.html", &host).unwrap(),
            );
        }
        "/dorams/page/2/" => return StatusCode::OK.into_response(),
        _ => None,
    };
    if let Some(name) = list {
        let status = if path == "/dorams/" {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::OK
        };
        return html(status, fixture(name, &host).unwrap());
    }
    let not_found = || (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    let Some(id) = path
        .strip_prefix('/')
        .and_then(|p| p.strip_suffix(".html"))
        .and_then(|p| p.split_once('-'))
        .filter(|(id, rest)| {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && !rest.is_empty()
                && !rest.contains('/')
        })
        .map(|(id, _)| id.to_string())
    else {
        return not_found();
    };
    match id.as_str() {
        "1005" => {
            return html(
                StatusCode::FORBIDDEN,
                fixture("post_1005.html", &host).unwrap(),
            );
        }
        "1006" => return StatusCode::OK.into_response(),
        _ => {}
    }
    let body = (phase == "changed")
        .then(|| fixture(&format!("changed_{id}.html"), &host))
        .flatten()
        .or_else(|| fixture(&format!("post_{id}.html"), &host));
    let Some(body) = body else {
        return not_found();
    };
    let status = if id == "1004" {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    html(status, body)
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
    let ts = &mut cfg.trackers.anistar;
    ts.host = host.into();
    ts.parse_delay = 0;
    ts.log = true;
    cfg.log_parsers = true;
    cfg
}

fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> Arc<Cron> {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    Cron::new(cfg, db.clone(), fetcher, data)
}

/// Ответ маршрута, как `anistarReply` генератора: код и тело.
async fn reply(cron: &Cron, query: &str) -> Value {
    let r = cron
        .run("anistar", "parse", &parse_query(query))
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

/// Бакеты и индекс, как `anistarDump` генератора: у раздачи без даты
/// год — «сейчас».
fn dump(db: &Arc<Db>, host: &str, start: GoTime) -> (Value, Value) {
    db.save_changes_to_file_now().unwrap();
    let mut buckets = serde_json::Map::new();
    let mut index = serde_json::Map::new();
    for (key, info) in db.master_entries() {
        let when = gotime::format_rfc3339_nano(info.update_time);
        index.insert(key.clone(), mask_time(&when, start));
        let b = db.open_read_no_cache(&key).unwrap();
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
            if row["createTime"] == "<now>" {
                row["relased"] = json!("<now>");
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

/// Пока парсер качает `.torrent`, другой трекер пишет в тот же бакет. У Go запись
/// другого пропадает: парсер сохраняет бакет таким, каким его прочитал. Так в живом
/// прогоне 12 раздач остались без размера.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_saved_by_another_parser_survives() {
    type Gate = Arc<(Notify, Notify)>;
    async fn site(State(gate): State<Gate>, uri: Uri) -> Response {
        let body = match uri.path() {
            "/anime/" => r#"<a href="/77-x.html">x</a>"#,
            "/77-x.html" => {
                r#"<h1>Name / Orig</h1><div id="torrent_7_info" class="torrent"></div>"#
            }
            "/engine/gettorrent.php" => {
                gate.0.notify_one();
                gate.1.notified().await;
                return torrent("7", StatusCode::OK);
            }
            _ => "",
        };
        html(StatusCode::OK, body.into())
    }
    let gate = Gate::default();
    let app = axum::Router::new().fallback(site).with_state(gate.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    let run = tokio::spawn(async move { reply(&cron, "limit_page=1").await });
    gate.0.notified().await;
    let key = name_to_hash("Name", "Orig");
    let other = json!({"other": {"title": "Name / Orig [1080p]", "trackerName": "anidub"}});
    let other = serde_json::from_value(other).unwrap();
    db.save_bucket(&key, other, GoTime::now());
    gate.1.notify_one();
    assert_eq!(run.await.unwrap()["added"], 1);
    let b = db.open_read(&key).unwrap();
    let urls: Vec<&String> = b.keys().collect();
    assert_eq!(urls, [&format!("{host}/77-x.html?e=1&id=7"), "other"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("anistar", &mut want);
    let site: Shared = Arc::new(Mutex::new(Site {
        phase: "normal",
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), &work));
    let cron = setup(cfg.clone(), &db, &work);
    assert!(cron.has_route("anistar", "parse"));
    for op in ["parselatest", "parsealltask", "updatetasksparse"] {
        assert!(!cron.has_route("anistar", op), "{op}");
        assert!(
            cron.run("anistar", op, &parse_query("")).await.is_none(),
            "{op}"
        );
    }
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let set_phase = |p: &'static str| site.lock().unwrap().phase = p;
    let take = || Value::Array(std::mem::take(&mut site.lock().unwrap().requests));
    macro_rules! run {
        ($name:expr, $phase:expr, $query:expr) => {{
            set_phase($phase);
            let r = reply(&cron, $query).await;
            got.insert($name.to_string(), r);
            requests.insert($name.to_string(), take());
        }};
    }

    // Бакет «Каталог / Directory» не читается (на его месте каталог): все
    // записи страницы — failed.
    std::fs::create_dir_all(db.path_db(&name_to_hash("Каталог", "Directory"))).unwrap();
    run!("first", "normal", "");
    run!("repeat", "normal", "limit_page=1");
    // У 502 лишний тип: запись без изменений, но бакет пишется из-за 501
    // (название и сиды), и типы заменяются на месте; так же у 1102, соседа
    // 1101. У 1101 magnet в базе — пробел, а у хентая название с пробелом в
    // конце: .torrent качается снова.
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
        "Наруто\u{a0}& друзья",
        "Naruto",
        "/1001-naruto.html?e=13&id=502",
        "types",
        json!(["anime", "extra"]),
    );
    edit(
        "Дорама",
        "Drama",
        "/3001-dorama.html?e=01&id=1101",
        "magnet",
        json!(" "),
    );
    edit(
        "Дорама",
        "Drama",
        "/3001-dorama.html?e=03&id=1102",
        "types",
        json!(["serial", "extra"]),
    );
    edit(
        "Хентай",
        "Hentai",
        "/2001-hentai.html?e=7&id=1001",
        "title",
        json!("Хентай / Hentai — Серия 7 "),
    );
    run!("changed", "changed", "limit_page=0&limitPage=1");
    run!("negative", "forbidden", "limit_page=-1&limitPage=5");

    // Второй прогон, пока первый ждёт ответа: «work».
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = site.lock().unwrap();
        s.held = Some((held.clone(), release.clone()));
        s.phase = "hold";
    }
    let first = {
        let cron = cron.clone();
        tokio::spawn(async move { reply(&cron, "limit_page=1").await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&cron, "limit_page=1").await);
    set_phase("forbidden");
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    requests.insert("held".into(), take());

    let other = setup(config("///"), &db, &work);
    got.insert("conf".into(), reply(&other, "limit_page=1").await);
    set_phase("forbidden");
    let other = setup(config(&format!("{host}//")), &db, &work);
    got.insert("slash".into(), reply(&other, "limit_page=1").await);
    requests.insert("slash".into(), take());
    let other = setup(config("http://127.0.0.1:1"), &db, &work);
    got.insert("refused".into(), reply(&other, "").await);

    let log = std::fs::read_to_string(work.join("log/anistar.log")).unwrap();
    let mut lines: Vec<String> = log
        .replace(&host, "http://HOST")
        .trim()
        .lines()
        .map(|l| l.split_once(" | ").map_or(l, |(_, rest)| rest).to_string())
        .collect();
    lines.sort();
    let requests: Value = serde_json::from_str(
        &Value::Object(requests)
            .to_string()
            .replace(&host, "http://HOST"),
    )
    .unwrap();
    got.insert("requests".into(), requests);
    got.insert("log".into(), json!(lines));
    let (buckets, index) = dump(&db, &host, start);
    got.insert("buckets".into(), buckets);
    got.insert("index".into(), index);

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

/// `parseDelay` — после каждой страницы раздачи, записи которой сохранены;
/// перед `.torrent` паузы нет.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    async fn site(State(log): State<Arc<PauseLog>>, uri: Uri) -> Response {
        log.request(uri.path());
        match uri.path() {
            "/anime/" => html(
                StatusCode::OK,
                b"<a href=\"/21-a.html\"></a><a href=\"/23-c.html\"></a>\
                  <a href=\"/24-d.html\"></a><a href=\"/22-b.html\"></a>"
                    .to_vec(),
            ),
            "/21-a.html" | "/22-b.html" | "/24-d.html" => html(
                StatusCode::OK,
                format!(
                    "<h1>{}</h1><div id=\"torrent_{}_info\" class=\"torrent\"></div>",
                    uri.path(),
                    &uri.path()[1..3]
                )
                .into_bytes(),
            ),
            "/23-c.html" => html(StatusCode::OK, b"<h1>C</h1>".to_vec()),
            "/engine/gettorrent.php" => torrent("x", StatusCode::OK),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
    let log: Arc<PauseLog> = Arc::default();
    let app = axum::Router::new().fallback(site).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&format!("http://{addr}"));
    cfg.trackers.anistar.parse_delay = 400;
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    // Бакет /24-d.html не читается: запись — failed, паузы после неё нет.
    std::fs::create_dir_all(db.path_db(&name_to_hash("/24-d.html", "/24-d.html"))).unwrap();
    cron.ctx().record_pauses(log.clone());
    let r = reply(&cron, "limit_page=1").await;
    assert_eq!((&r["added"], &r["failed"]), (&json!(2), &json!(1)), "{r}");
    // После записи страницы — пауза; после страницы без торрентов и после
    // неудачной записи — нет.
    assert_eq!(
        log.take(),
        [
            "/anime/",
            "/21-a.html",
            "/engine/gettorrent.php",
            "pause 400",
            "/23-c.html",
            "/24-d.html",
            "/22-b.html",
            "/engine/gettorrent.php",
            "pause 400",
            "/hentai/",
            "/dorams/",
        ]
    );
}
