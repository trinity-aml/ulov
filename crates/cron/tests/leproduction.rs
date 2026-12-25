//! leproduction: `/cron/leproduction/parse` против поддельного сайта
//! (синтетика в UTF-8) и сверка с настоящим Go-парсером
//! (`tests/golden/leproduction.json`, `tools/cron-golden/leproduction.go`):
//! ответы, запросы по разделам, журнал, база и время бакетов в индексе.

use std::collections::BTreeMap;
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

/// Файл фикстуры: `%HOST%` — адрес сайта, `%UPHOST%` — он же со схемой
/// заглавными, `%BADUTF8%` — байты F0 9F 98.
fn fixture(name: &str, host: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/leproduction")
        .join(name);
    let raw = std::fs::read_to_string(path).ok()?;
    let upper = format!("HTTP://{}", host.trim_start_matches("http://"));
    let text = raw.replace("%UPHOST%", &upper).replace("%HOST%", host);
    let mut out = Vec::new();
    for (i, part) in text.split("%BADUTF8%").enumerate() {
        if i > 0 {
            out.extend_from_slice(b"\xf0\x9f\x98");
        }
        out.extend_from_slice(part.as_bytes());
    }
    Some(out)
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/leproduction.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("leproduction must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `leproductionSite` генератора: запросы
/// разложены по разделам.
#[derive(Default)]
struct Site {
    host: String,
    phase: &'static str,
    requests: BTreeMap<String, Vec<Value>>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
}

type Shared = Arc<Mutex<Site>>;

fn header_str(h: &HeaderMap, name: header::HeaderName) -> String {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn html(status: StatusCode, body: impl Into<Vec<u8>>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body.into(),
    )
        .into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "404 page not found\n").into_response()
}

/// Раздел запроса (`leproductionCategory`): первая часть пути, у страницы
/// скачивания — по первой цифре номера.
fn category(uri: &Uri) -> String {
    if uri.path() == "/index.php" {
        let id = parse_query(uri.query().unwrap_or("")).get("id");
        return match id.bytes().next() {
            Some(b'1') => "anime",
            Some(b'2') => "dorama",
            Some(b'5') => "fulcartoon",
            Some(b'6') => "cartoon",
            _ => "other",
        }
        .to_string();
    }
    let path = uri.path().trim_start_matches('/');
    path.split('/').next().unwrap_or("").to_string()
}

/// Номер раздачи из адреса `…/<номер>-<слово>.html`.
fn post_id(path: &str) -> Option<String> {
    let file = path.rsplit('/').next()?.strip_suffix(".html")?;
    let (id, _) = file.split_once('-')?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
}

async fn handle(State(site): State<Shared>, uri: Uri, headers: HeaderMap) -> Response {
    let (mut phase, held, host) = {
        let mut s = site.lock().unwrap();
        s.requests.entry(category(&uri)).or_default().push(json!({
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
        phase = "changed";
    }
    let path = uri.path();
    if path == "/index.php" {
        let q = parse_query(uri.query().unwrap_or(""));
        let id = q.get("id");
        return if q.get("do") != "download" {
            not_found()
        } else if id == "121" {
            html(
                StatusCode::OK,
                r#"<a class="b" HREF = "magnet:?xt=urn:btih:1210000000000000000000000000000000000121&amp;dn=Header Name">m</a>"#,
            )
        } else if id == "1132" {
            html(
                StatusCode::OK,
                r#"<a href="magnet:?xt=urn:btih:1132000000000000000000000000000000001132">m</a>"#,
            )
        } else if id == "12" {
            html(
                StatusCode::OK,
                "<a href=\"magnet:?xt=urn:btih:1212121212121212121212121212121212121212&amp;dn=naruto12\">",
            )
        } else if id == "1112" {
            html(
                StatusCode::OK,
                "<p>magnet:?xt=urn:btih:1112000000000000000000000000000000001112&amp;dn=raw<br></p>",
            )
        } else if id == "1111" && phase != "normal" {
            html(
                StatusCode::NOT_FOUND,
                r#"<a href="magnet:?xt=urn:btih:1111000000000000000000000000000000001111">m</a>"#,
            )
        } else {
            html(StatusCode::NOT_FOUND, "<p>Нет файла</p>")
        };
    }
    let list = match path {
        "/anime/" if phase == "broken" => Some("broken_anime_1.html"),
        "/anime/" => Some("list_anime_1.html"),
        "/anime/page/2/" => Some("list_anime_2.html"),
        "/anime/page/3/" => Some("list_anime_3.html"),
        "/film/" => Some("list_film_1.html"),
        "/fulcartoon/" => Some("list_fulcartoon_1.html"),
        "/cartoon/" => Some("list_cartoon_1.html"),
        "/cartoon/page/2/" => Some("list_cartoon_2.html"),
        "/dorama/" => {
            return html(
                StatusCode::NOT_FOUND,
                fixture("list_dorama_1.html", &host).unwrap(),
            );
        }
        "/serial/" => return StatusCode::OK.into_response(),
        _ => None,
    };
    if let Some(name) = list {
        return html(StatusCode::OK, fixture(name, &host).unwrap());
    }
    let Some(id) = post_id(path) else {
        return not_found();
    };
    if id == "1005" {
        return StatusCode::OK.into_response();
    }
    let body = (phase != "normal")
        .then(|| fixture(&format!("changed_{id}.html"), &host))
        .flatten()
        .or_else(|| fixture(&format!("post_{id}.html"), &host));
    let status = match id.as_str() {
        "1004" => StatusCode::NOT_FOUND,
        "1013" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::OK,
    };
    match body {
        Some(body) => html(status, body),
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
    let ts = &mut cfg.trackers.leproduction;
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

/// Ответ маршрута, как `leproductionReply` генератора: код и тело.
async fn reply(cron: &Cron, query: &str) -> Value {
    let r = cron
        .run("leproduction", "parse", &parse_query(query))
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

/// Осознанное отличие от Go: у каждого торрента страницы свой блок. В эталоне
/// соседи одни — 11 и 12 у «Наруто», и у Go торрент 12 («06-10», 720p) записан
/// как 11 («01-05», 1080p) с его magnet, размером и сидами.
fn own_blocks(want: &mut Value) {
    let text = |s: &str| {
        s.replace("?q=1080&id=12", "?q=720&id=12")
            .replace("[01-05 из 220]", "[06-10 из 220]")
            .replace("[1080p]", "[720p]")
    };
    let mut lines = 0;
    for line in want["log"].as_array_mut().unwrap() {
        let s = line.as_str().unwrap();
        if s.contains("&id=12 ") {
            *line = json!(text(s));
            lines += 1;
        }
    }
    assert_eq!(lines, 5);
    let mut log: Vec<String> = serde_json::from_value(want["log"].take()).unwrap();
    log.sort();
    want["log"] = json!(log);
    let bucket = want["buckets"]["наруто:naruto"].as_object_mut().unwrap();
    let url = "http://HOST/anime/1001-naruto.html?q=1080&id=12";
    let mut row = bucket.remove(url).unwrap();
    row["url"] = json!(text(url));
    row["title"] = json!(text(row["title"].as_str().unwrap()));
    row["magnet"] =
        json!("magnet:?xt=urn:btih:1212121212121212121212121212121212121212&dn=naruto12");
    row["quality"] = json!(720);
    let row = row.as_object_mut().unwrap();
    for k in ["sid", "pir", "size", "sizeName"] {
        row.remove(k);
    }
    bucket.insert(text(url), Value::Object(row.clone()));
}

/// Запись, которую Go завёл с качеством соседа, переезжает на свой адрес, а не
/// остаётся рядом с новой.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_with_the_wrong_quality_moves() {
    let site: Shared = Arc::new(Mutex::new(Site {
        phase: "normal",
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host);
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    let first = reply(&cron, "limit_page=1").await;
    let key = name_to_hash("Наруто", "Naruto");
    let mut b = db.open_read(&key).unwrap();
    let count = b.len();
    let (own, wrong) = (
        format!("{host}/anime/1001-naruto.html?q=720&id=12"),
        format!("{host}/anime/1001-naruto.html?q=1080&id=12"),
    );
    let mut row = b.remove(&own).unwrap().as_deref().unwrap().clone();
    let title = row["title"].clone();
    let created = json!("2020-01-01T00:00:00Z");
    row.insert("url".into(), json!(wrong));
    row.insert("title".into(), json!("Наруто / Naruto [1080p]"));
    row.insert("quality".into(), json!(1080));
    row.insert("ffprobe_tryingdata".into(), json!(1));
    row.insert("magnet".into(), json!("magnet:?xt=urn:btih:11"));
    row.insert("kept".into(), created.clone());
    b.insert(wrong.clone(), Some(row.into()));
    db.save_bucket(&key, b, GoTime::now());

    let second = reply(&cron, "limit_page=1").await;
    assert_eq!(second["added"], 0, "{second}");
    assert_eq!(second["failed"], first["failed"]);
    let b = db.open_read(&key).unwrap();
    assert_eq!(b.len(), count);
    assert!(!b.contains_key(&wrong));
    let row = b[&own].as_ref().unwrap();
    assert_eq!(row["url"], json!(own));
    assert_eq!(row["title"], title);
    assert_eq!(row["quality"], 720);
    assert_eq!(
        row["magnet"],
        "magnet:?xt=urn:btih:1212121212121212121212121212121212121212&dn=naruto12"
    );
    assert_eq!(row["kept"], created);

    // Своя запись уже есть: чужая её не вытесняет.
    let mut b = b.clone();
    let mut other = row.as_ref().clone();
    other.insert("url".into(), json!(wrong));
    other.insert("kept".into(), json!("other"));
    b.insert(wrong.clone(), Some(other.into()));
    db.save_bucket(&key, b, GoTime::now());
    reply(&cron, "limit_page=1").await;
    let b = db.open_read(&key).unwrap();
    assert_eq!(b[&own].as_ref().unwrap()["kept"], created);
    assert_eq!(b[&wrong].as_ref().unwrap()["kept"], "other");
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("leproduction", &mut want);
    own_blocks(&mut want);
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
    assert!(cron.has_route("leproduction", "parse"));
    for op in ["parselatest", "parsealltask", "updatetasksparse"] {
        assert!(!cron.has_route("leproduction", op), "{op}");
        assert!(
            cron.run("leproduction", op, &parse_query(""))
                .await
                .is_none(),
            "{op}"
        );
    }
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let set_phase = |p: &'static str| site.lock().unwrap().phase = p;
    let take = || json!(std::mem::take(&mut site.lock().unwrap().requests));
    macro_rules! run {
        ($name:expr, $phase:expr, $cron:expr, $query:expr) => {{
            set_phase($phase);
            let r = reply(&$cron, $query).await;
            got.insert($name.to_string(), r);
            requests.insert($name.to_string(), take());
        }};
    }

    run!("first", "normal", cron, "");
    // disable_trackers не проверяется; «/» в конце хоста отрезается.
    let mut repeat = config(&format!("{host}//"));
    repeat.disable_trackers = vec!["leproduction".into()];
    run!(
        "repeat",
        "normal",
        setup(repeat, &db, &work),
        "limit_page=1"
    );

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
    // magnet из пробела: качается снова.
    edit(
        "Заголовок & Ко",
        "Заголовок & Ко",
        "/anime/1002-zagolovok.html?q=480&id=121",
        &[("magnet", json!(" "))],
    );
    // createTime в базе новее времени прогона — запись 142 без изменений
    // (иначе каждый прогон её обновляет). У неё лишний тип, а бакет пишется
    // из-за 141 (сиды), и типы заменяются на месте.
    edit(
        "Далёкие",
        "Far Away",
        "/anime/1004-404.html?q=0&id=142",
        &[
            ("types", json!(["anime", "extra"])),
            ("createTime", json!("2999-01-01T00:00:00Z")),
        ],
    );
    // Отрицательный limit_page — по пейджеру.
    run!("changed", "changed", cron, "limit_page=-1");

    // Бакет «Каталог / Directory» не читается (на его месте каталог): все
    // записи страницы failed, и бакеты этой страницы не пишутся.
    std::fs::create_dir_all(db.path_db(&name_to_hash("Каталог", "Directory"))).unwrap();
    run!("broken", "broken", cron, "limit_page=1");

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
    set_phase("changed");
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    requests.insert("held".into(), take());

    run!("conf", "normal", setup(config("///"), &db, &work), "");
    run!("spaced", "normal", setup(config(" "), &db, &work), "");
    run!(
        "refused",
        "normal",
        setup(config("http://127.0.0.1:1"), &db, &work),
        ""
    );

    let log = std::fs::read_to_string(work.join("log/leproduction.log")).unwrap();
    let mut lines: Vec<String> = log
        .replace(&host, "http://HOST")
        .trim()
        .split('\n')
        .map(|l| l.split_once(" | ").map_or(l, |(_, rest)| rest).to_string())
        .collect();
    lines.sort();
    // Своего magnet у торрента 12 в блоке нет: страница скачивания — у новой
    // записи и при смене названия.
    for (phase, list) in &mut requests {
        let Some(list) = list.get_mut("anime").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = list.len();
        list.retain(|r| r["uri"] != "/index.php?do=download&id=12");
        let asked = usize::from(phase == "first" || phase == "changed");
        assert_eq!(before - list.len(), asked, "{phase}");
    }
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
    let got: Value = serde_json::from_str(
        &Value::Object(got)
            .to_string()
            .replace(&upper, "HTTP://HOST"),
    )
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

/// `parseDelay` — только перед страницами раздела со второй: ни перед
/// первой страницей, ни после страницы, по которой узнаётся последняя, ни
/// перед страницами раздач паузы нет.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    async fn site(State(log): State<Arc<PauseLog>>, uri: Uri) -> Response {
        log.request(uri.path());
        let path = uri.path().to_string();
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        match parts.as_slice() {
            [cat] => html(
                StatusCode::OK,
                format!(
                    "<a href=\"/{cat}/page/2/\">2</a><h3><a href=\"/{cat}/1-x.html\">x</a></h3>"
                ),
            ),
            [cat, "page", "2"] => html(
                StatusCode::OK,
                format!("<h3><a href=\"/{cat}/2-x.html\">x</a></h3>"),
            ),
            [cat, post] if post.ends_with("-x.html") => html(
                StatusCode::OK,
                format!(
                    "<h1>Имя {cat} {post}</h1><div id=\"torrent_1_info\"></div>\
                     <a href=\"magnet:?xt=urn:btih:{}\">m</a>",
                    "a".repeat(40)
                ),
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
    cfg.trackers.leproduction.parse_delay = 300;
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    cron.ctx().record_pauses(log.clone());
    let r = reply(&cron, "").await;
    assert_eq!(r["added"], 12, "{r}");
    let want: Vec<String> = ["anime", "cartoon", "dorama", "film", "fulcartoon", "serial"]
        .iter()
        .flat_map(|cat| {
            [
                format!("/{cat}/"),
                format!("/{cat}/"),
                format!("/{cat}/1-x.html"),
                "pause 300".into(),
                format!("/{cat}/page/2/"),
                format!("/{cat}/2-x.html"),
            ]
        })
        .collect();
    assert_eq!(log.take(), want);
}
