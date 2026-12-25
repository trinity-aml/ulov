//! anidub: `/cron/anidub/parse` против поддельного каталога DLE (синтетика в
//! UTF-8) и сверка с настоящим Go-парсером (`tests/golden/anidub.json`,
//! `tools/cron-golden/anidub.go`): ответы, запросы по прогонам, журнал,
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

/// Файл фикстуры: `%HOST%` — адрес сайта, `%HOSTPORT%` — он же без схемы,
/// `%BADUTF8%` — байты F0 9F 98.
fn fixture(name: &str, host: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/anidub")
        .join(name);
    let raw = std::fs::read(path).ok()?;
    let host_port = host.trim_start_matches("http://");
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw.as_slice();
    loop {
        let next = [
            (&b"%HOSTPORT%"[..], host_port.as_bytes()),
            (&b"%HOST%"[..], host.as_bytes()),
            (&b"%BADUTF8%"[..], &b"\xf0\x9f\x98"[..]),
        ]
        .into_iter()
        .filter_map(|(pat, with)| {
            rest.windows(pat.len())
                .position(|w| w == pat)
                .map(|i| (i, pat.len(), with))
        })
        .min_by_key(|(i, _, _)| *i);
        let Some((i, len, with)) = next else {
            break;
        };
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(with);
        rest = &rest[i + len..];
    }
    out.extend_from_slice(rest);
    Some(out)
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/anidub.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("anidub must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `anidubSite` генератора.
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
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

fn torrent(id: &str) -> Response {
    let file = format!("anidub-{id}.mkv");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-bittorrent")],
        format!(
            "d8:announce13:http://t/annc13:announce-listll13:http://t/anncel17:udp://u.example:1ee4:infod6:lengthi1e4:name{}:{file}ee",
            file.len()
        ),
    )
        .into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "404 page not found\n").into_response()
}

/// Номер раздачи из адреса `…/<номер>-<слово>.html`.
fn post_id(path: &str) -> Option<String> {
    let file = path.rsplit('/').next()?.strip_suffix(".html")?;
    let (id, _) = file.split_once('-')?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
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
    if phase == "hold" {
        let (held, release) = held.unwrap();
        held.notify_one();
        release.notified().await;
        return html(StatusCode::OK, b"<html>dle-content</html>".to_vec());
    }
    let path = uri.path();
    if path == "/engine/download.php" {
        let id = parse_query(uri.query().unwrap_or("")).get("id");
        return match id.as_str() {
            "1014" => not_found(),
            "1015" => html(
                StatusCode::OK,
                "<html>Войдите, чтобы скачать</html>".as_bytes().to_vec(),
            ),
            "1029" => {
                let mut r = torrent(&id);
                *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                r
            }
            _ => torrent(&id),
        };
    }
    let list = match path {
        "/" => Some("list_1.html"),
        "/page/2/" => Some("list_2.html"),
        "/page/3/" => Some("list_3.html"),
        "/page/5/" => Some("list_5.html"),
        "/page/4/" => {
            return html(
                StatusCode::NOT_FOUND,
                fixture("list_4.html", &host).unwrap(),
            );
        }
        "/page/6/" => return StatusCode::OK.into_response(),
        _ => None,
    };
    if let Some(name) = list {
        return html(StatusCode::OK, fixture(name, &host).unwrap());
    }
    let Some(id) = post_id(path) else {
        return not_found();
    };
    if phase == "changed" && id == "1003" {
        return not_found();
    }
    let body = (phase == "changed")
        .then(|| fixture(&format!("changed_{id}.html"), &host))
        .flatten()
        .or_else(|| fixture(&format!("post_{id}.html"), &host));
    match body {
        Some(body) if id == "1028" => html(StatusCode::MULTIPLE_CHOICES, body),
        Some(body) => html(StatusCode::OK, body),
        None => not_found(),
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
    let ts = &mut cfg.trackers.anidub;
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

/// Ответ маршрута, как `anidubReply` генератора: код и тело.
async fn reply(cron: &Cron, query: &str) -> Value {
    let r = cron
        .run("anidub", "parse", &parse_query(query))
        .await
        .unwrap();
    let mut body = r.body;
    body["code"] = json!(r.status);
    body
}

/// Время не раньше начала прогона — «<now>», за сутки до него — «<yesterday>».
fn mask_time(v: &str, start: GoTime) -> Value {
    let day = 86_400 * 1_000_000_000;
    match gotime::parse_rfc3339_strict(v) {
        Some(t) if t >= start => json!("<now>"),
        Some(t) if t.unix_nanos() >= start.unix_nanos() - day => json!("<yesterday>"),
        _ => json!(v),
    }
}

/// Бакеты и индекс, как дамп генератора.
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

/// Ошибка чтения бакета — только путь бакета: текст разный (Go открывает
/// каталог и падает на чтении gzip — «filedb: <путь> is not readable as
/// gzip: read <путь>: is a directory», здесь — на открытии: «open <путь>: Is
/// a directory (os error 21)»). Текст отказа соединения — от HTTP-клиента,
/// он не сравнивается.
fn normalize_errors(v: &mut Value, work: &Path) {
    if let Some(e) = v["broken"]["error"].as_str() {
        let e = e.replace(&work.display().to_string(), "WORK");
        let path = e
            .split([' ', ':'])
            .find(|w| w.starts_with("WORK/fdb/"))
            .unwrap_or_default()
            .to_string();
        v["broken"]["error"] = json!(path);
    }
    if v["refused"].get("error").is_some() {
        v["refused"]["error"] = json!("<connection refused>");
    }
}

/// Качество стоит только на вкладке страницы раздачи (снято с живого сайта):
/// оно попадает в название, и второй прогон его не теряет, даже если страница
/// раздачи не открылась.
#[tokio::test(flavor = "multi_thread")]
async fn the_tab_quality_goes_to_the_title() {
    async fn site(State(gone): State<Arc<Mutex<bool>>>, uri: Uri) -> Response {
        match uri.path() {
            "/" => html(
                StatusCode::OK,
                "<div id=\"dle-content\"><article><a href=\"/anime_tv/77-x.html\">Имя / Name [1 из 2]</a></article></div>".into(),
            ),
            "/engine/download.php" => torrent("77"),
            _ if *gone.lock().unwrap() => not_found(),
            _ => html(
                StatusCode::OK,
                "<a href=\"#tv1080\">TV (1080p)</a><div id=\"tv1080\"><div id=\"torrent_77_info\"><a href=\"/engine/download.php?id=77\">Скачать</a></div></div>".into(),
            ),
        }
    }
    let gone = Arc::new(Mutex::new(false));
    let app = axum::Router::new().fallback(site).with_state(gone.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    for (pass, dead) in [("added", false), ("updated", false), ("updated", true)] {
        *gone.lock().unwrap() = dead;
        let r = reply(&cron, "").await;
        assert_eq!(r[pass], 1, "{r}");
        let b = db.open_read(&name_to_hash("Имя", "Name")).unwrap();
        let row = b[&format!("{host}/anime_tv/77-x.html")].as_ref().unwrap();
        assert_eq!(row["title"], "Имя / Name [1 из 2] [1080p]");
        assert_eq!(row["quality"], 1080);
    }
    let log = std::fs::read_to_string(root.path().join("log/anidub.log")).unwrap();
    assert_eq!(log.matches("[1080p]").count(), 3, "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("anidub", &mut want);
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
    assert!(cron.has_route("anidub", "parse"));
    for op in ["parselatest", "parsealltask", "updatetasksparse"] {
        assert!(!cron.has_route("anidub", op), "{op}");
        assert!(
            cron.run("anidub", op, &parse_query("")).await.is_none(),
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

    run!("first", "normal", "");
    run!("range", "normal", "parseFrom=4&parseTo=2");
    run!("tail", "normal", "parseFrom=6");
    run!("repeat", "normal", "parseFrom=1&parseTo=1");
    // У «Год ноль» дата 0000 не новее неразборчивого createTime, а sid
    // меняется без updateTime: время fileTime — нулевое, и запись бакета
    // берёт «сейчас». У 1025 updateTime неразборчив, pir меняется без
    // updateTime: время бакета — createTime.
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
    edit(
        "Год ноль",
        "Year Zero",
        "/anime_tv/1011-god0.html",
        &[
            ("sid", json!(5)),
            ("updateTime", json!("2020-01-01 10:00:00")),
            ("createTime", json!("2021-01-01 00:00:00")),
        ],
    );
    edit(
        "Имя",
        "Имя",
        "/anime_tv/1025-slash.html",
        &[("pir", json!(7)), ("updateTime", json!("garbage"))],
    );
    // У 1041 лишний тип: запись без изменений, но бакет пишется из-за 1040
    // («Сегодня»), и типы заменяются на месте.
    edit(
        "Дубль",
        "Double",
        "/anime_tv/1041-dubl.html",
        &[("types", json!(["anime", "serial", "extra"]))],
    );
    run!("changed", "changed", "parseTo=1");
    // Бакет «Каталог / Directory» не читается (на его месте каталог):
    // ошибка, и «Свежая» с той же страницы не записывается.
    std::fs::create_dir_all(db.path_db(&name_to_hash("Каталог", "Directory"))).unwrap();
    run!("broken", "normal", "parseFrom=5");

    // Второй прогон, пока первый ждёт ответа: «work».
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = site.lock().unwrap();
        s.held = Some((held.clone(), release.clone()));
        s.phase = "hold";
    }
    let first = {
        let cron = cron.clone();
        tokio::spawn(async move { reply(&cron, "parseFrom=3").await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&cron, "parseFrom=3").await);
    set_phase("normal");
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    requests.insert("held".into(), take());

    let mut disabled = config(&host);
    disabled.disable_trackers = vec!["rutor".into(), " AniDub ".into()];
    got.insert(
        "disabled".into(),
        reply(&setup(disabled, &db, &work), "").await,
    );
    got.insert(
        "conf".into(),
        reply(&setup(config(" / "), &db, &work), "").await,
    );
    let spaced = setup(config(&format!("  {host}//  ")), &db, &work);
    got.insert("spaced".into(), reply(&spaced, "parseFrom=3").await);
    requests.insert("spaced".into(), take());
    let refused = setup(config("http://127.0.0.1:1"), &db, &work);
    got.insert("refused".into(), reply(&refused, "").await);

    let log = std::fs::read_to_string(work.join("log/anidub.log")).unwrap();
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

    // Адрес со схемой заглавными: «HTTP://HOST».
    let upper = format!("HTTP://{}", host.trim_start_matches("http://"));
    let mut got: Value = serde_json::from_str(
        &Value::Object(got)
            .to_string()
            .replace(&upper, "HTTP://HOST"),
    )
    .unwrap();
    normalize_errors(&mut got, &work);
    normalize_errors(&mut want, Path::new("WORK"));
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

/// `parseDelay` — только перед каждой страницей каталога, кроме первой;
/// страницы раздач и `.torrent` идут без пауз.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    async fn site(State(log): State<Arc<PauseLog>>, uri: Uri) -> Response {
        log.request(uri.path());
        let card = |id: &str| {
            format!(
                "<article><a href=\"/anime_tv/{id}-x.html\">Имя {id} / Name {id}</a>\
                 <li><b>Дата:</b> 01-01-2020</li></article>"
            )
        };
        match uri.path() {
            "/page/2/" | "/page/3/" => html(
                StatusCode::OK,
                format!(
                    "<div id=\"dle-content\">{}{}</div>",
                    card(&uri.path()[6..7]),
                    card(&format!("{}0", &uri.path()[6..7]))
                )
                .into_bytes(),
            ),
            "/engine/download.php" => torrent("x"),
            p if p.ends_with("-x.html") => html(
                StatusCode::OK,
                b"<a href=\"engine/download.php?id=1\">x</a>".to_vec(),
            ),
            _ => not_found(),
        }
    }
    let log: Arc<PauseLog> = Arc::default();
    let app = axum::Router::new().fallback(site).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&format!("http://{addr}"));
    cfg.trackers.anidub.parse_delay = 400;
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    cron.ctx().record_pauses(log.clone());
    let r = reply(&cron, "parseFrom=2&parseTo=3").await;
    assert_eq!(r["added"], 4, "{r}");
    assert_eq!(
        log.take(),
        [
            "/page/2/",
            "/anime_tv/2-x.html",
            "/engine/download.php",
            "/anime_tv/20-x.html",
            "/engine/download.php",
            "pause 400",
            "/page/3/",
            "/anime_tv/3-x.html",
            "/engine/download.php",
            "/anime_tv/30-x.html",
            "/engine/download.php",
        ]
    );
}
