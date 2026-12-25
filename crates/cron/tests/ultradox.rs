//! ultradox: все четыре операции `/cron/ultradox/*` против поддельного сайта
//! и сверка с настоящим Go-парсером (`tests/golden/ultradox.json`,
//! `tools/cron-golden/ultradox.go`): ответы, запросы, заголовки, задачи и база.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::{Value, json};
use ulov_cron::Cron;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;
use ulov_filedb::gourl::parse_query;

static REAL_PAGER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/page/[0-9]+/").unwrap());
static DETAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/(serial-hd|hd|rufilm|anime)/([0-9]+)-([^/]+)\.html$").unwrap());
static FIRST_PAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/([a-z-]+)/page/1/$").unwrap());

/// Задачи прошлого запуска, как `ultradoxPlantedTasks`.
const PLANTED_TASKS: &str = concat!(
    r#"{"nerufilm":[{"updateTime":"0001-01-01T00:00:00","page":1}],"#,
    r#""serial-hd":[{"updateTime":"0001-01-01T00:00:00","page":5}],"#,
    r#""webrips":[{"updateTime":"0001-01-01T00:00:00","page":9}]}"#
);

const HEADER_NAMES: [&str; 11] = [
    "Accept",
    "Accept-Language",
    "Cache-Control",
    "Pragma",
    "Referer",
    "Sec-Fetch-Dest",
    "Sec-Fetch-Mode",
    "Sec-Fetch-Site",
    "Sec-Fetch-User",
    "Upgrade-Insecure-Requests",
    "User-Agent",
];

const TRACKER_TAIL: &str = "&tr=http%3A%2F%2Fultradox.studio%3A2710%2Fannounce";

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ultradox")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/ultradox.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn golden_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local ultradox must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn blocks(text: &str) -> BTreeMap<String, String> {
    text.split("<!-- section: ")
        .skip(1)
        .filter_map(|part| {
            let (name, rows) = part.split_once(" -->\n")?;
            Some((name.to_string(), rows.to_string()))
        })
        .collect()
}

fn wrap(rows: &str, pager: &str) -> String {
    format!(
        r#"<html><head><title>Ultradox</title></head><body><table class="torrent-table"><tbody>{rows}</tbody></table>{pager}</body></html>"#
    )
}

fn pager(links: &[&str]) -> String {
    let mut out = String::from(r#"<div class="navigation">"#);
    for l in links {
        out.push_str(&format!(r#"<a href="{l}">{l}</a> "#));
    }
    out.push_str("</div>");
    out
}

fn magnet(hash: &str, xl: i64, dn: &str, tail: &str) -> String {
    format!("magnet:?xt=urn:btih:{hash}&xl={xl}&dn={dn}{tail}")
}

/// Страница раздачи, как `ultradoxDetail`.
fn detail(path: &str, snapshot: &str) -> (StatusCode, String) {
    if path == "/serial-hd/54741-jejforija-3-sezon.html" {
        return (StatusCode::OK, snapshot.to_string());
    }
    if path.contains("x-404") {
        return (
            StatusCode::NOT_FOUND,
            "<html><body>404</body></html>".into(),
        );
    }
    if path.contains("x-503") {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "<html><body>503 Service Temporarily Unavailable</body></html>".into(),
        );
    }
    let m = DETAIL.captures(path).unwrap();
    let id: i64 = m[2].parse().unwrap();
    let name = m[3].replace('-', ".");
    let hash = |k: i64| format!("{k:04}{id:036x}");
    let mut year =
        r#"<ul class="info"><li itemprop="copyrightYear"><span>Год:</span> 2025</li></ul>"#;
    let link = |magnet: String| {
        format!(r#"<li class="release__torrents-item"><a href="{magnet}">magnet</a></li>"#)
    };
    let links: Vec<String> = if path.contains("x-nomagnet") {
        vec!["<li>Раздача удалена</li>".into()]
    } else if path.contains("x-escaped") {
        vec![link(
            magnet(&hash(1), 123, "Escaped.2023.WEB-DL.avi.torrent", "").replace('&', "&amp;"),
        )]
    } else if path.contains("x-dup") {
        let tail = "&amp;tr=http%3A%2F%2Fultradox.studio%3A2710%2Fannounce&amp;tr=udp%3A%2F%2Fexplodie.org%3A6969%2Fannounce";
        vec![
            link(magnet(
                &hash(1).to_uppercase(),
                21_648_023_723,
                "Trassa.more.more.2026O.TELECINE.1O8Op.mkv.torrent",
                tail,
            )),
            format!("<li>{}</li>", magnet(&hash(1), 1, "Copy.torrent", "")),
            link(magnet(
                &hash(2),
                1_073_741_824 + 5_368_709,
                "Trassa.more.more.2026O.TELECINE.avi.torrent",
                TRACKER_TAIL,
            )),
        ]
    } else if path.contains("x-cut") {
        vec![format!(
            "<p>{}<br></p>",
            magnet(&hash(1), 5, "Cut.Film.2023.WEB-DL.avi.torrent", "")
        )]
    } else if path.contains("x-tiny") {
        vec![
            link(magnet("abc", 0, "Tiny.2022.WEB-DL.avi.torrent", "")),
            link(magnet(
                "ABCDEF0123",
                512,
                "Tiny.2022.WEB-DL.1O8Op.mkv.torrent",
                "",
            )),
            link(magnet("fedcba98", 1536, "Tiny.US.S01.720p.torrent", "")),
            link(magnet(
                "0123456789",
                1_288_490_188,
                "Tiny.UK.S01E02.400p.torrent",
                "",
            )),
        ]
    } else if path.contains("x-ts") {
        vec![link(magnet(
            &hash(1),
            734_003_200,
            "Body.PARTS.2024.avi.torrent",
            TRACKER_TAIL,
        ))]
    } else if path.contains("x-noorig") {
        vec![
            link(magnet(
                &hash(1),
                1_181_116_006,
                "S01.1080p.Ru.Ultradox.torrent",
                TRACKER_TAIL,
            )),
            link(magnet(
                &hash(2),
                1_207_959_552,
                "S01.720p.Ru.Ultradox.torrent",
                TRACKER_TAIL,
            )),
        ]
    } else {
        let serial = path.starts_with("/serial-hd/") || path.starts_with("/anime/");
        let (dn1, dn2) = if serial {
            (
                format!("{name}.S01.1080p.Ru.Ultradox.torrent"),
                format!("{name}.S01.720p.Ru.Ultradox.torrent"),
            )
        } else {
            (
                format!("{name}.2025.D.BDRip.1O8Op.mkv.torrent"),
                format!("{name}.2025.D.BDRip.avi.torrent"),
            )
        };
        vec![
            link(magnet(&hash(1), id * 1_000_003, &dn1, TRACKER_TAIL)),
            link(magnet(&hash(2), id * 7, &dn2, TRACKER_TAIL)),
        ]
    };
    if path.contains("x-noyear") {
        year = "";
    }
    (
        StatusCode::OK,
        format!(
            r#"<html><head><title>{}</title></head><body>{year}<ul class="release__torrents">{}</ul></body></html>"#,
            &m[3],
            links.join("\n")
        ),
    )
}

#[derive(Default)]
struct Counts {
    front: i64,
    listing: i64,
    detail: i64,
    log: Vec<String>,
    headers: BTreeMap<String, BTreeMap<String, String>>,
}

impl Counts {
    fn note(&mut self, side: &str, h: &HeaderMap) {
        self.headers.entry(side.to_string()).or_insert_with(|| {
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
        let out = json!({"front": self.front, "listing": self.listing, "detail": self.detail});
        self.front = 0;
        self.listing = 0;
        self.detail = 0;
        out
    }
}

#[derive(Clone)]
struct Mirror {
    listings: Arc<BTreeMap<String, String>>,
    snapshot: Arc<String>,
    counts: Arc<Mutex<Counts>>,
}

#[derive(Clone)]
struct Front {
    mirror: String,
    counts: Arc<Mutex<Counts>>,
}

/// Тот же сайт, что `ultradoxSite.servers`: (хост, зеркало).
async fn serve_site(counts: Arc<Mutex<Counts>>) -> (String, String) {
    async fn mirror(State(site): State<Mirror>, uri: Uri, headers: HeaderMap) -> Response {
        let mut c = site.counts.lock().unwrap();
        c.note("mirror", &headers);
        c.log.push(uri.path().to_string());
        let mut path = uri.path().to_string();
        if let Some(m) = FIRST_PAGE.captures(&path) {
            path = format!("/{}/", &m[1]);
        }
        let (status, body) = if DETAIL.is_match(&path) {
            c.detail += 1;
            detail(&path, &site.snapshot)
        } else if path.starts_with("/camrip/") || path == "/hd/page/2/" {
            c.listing += 1;
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "<html><body>503 Service Temporarily Unavailable</body></html>".into(),
            )
        } else {
            c.listing += 1;
            match site.listings.get(&path) {
                Some(b) => (StatusCode::OK, b.clone()),
                None => (
                    StatusCode::NOT_FOUND,
                    "<html><body>404</body></html>".into(),
                ),
            }
        };
        drop(c);
        (
            status,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response()
    }

    async fn front(State(site): State<Front>, uri: Uri, headers: HeaderMap) -> Response {
        let mut c = site.counts.lock().unwrap();
        c.front += 1;
        c.note("front", &headers);
        drop(c);
        let target = format!(
            "{}{}",
            site.mirror,
            uri.path_and_query().map_or("/", |p| p.as_str())
        );
        (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, target)]).into_response()
    }

    let mirror_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mirror_url = format!("http://{}", mirror_listener.local_addr().unwrap());
    let rows = blocks(&fixture("synthetic_rows.html"));
    let rows = |name: &str| rows[name].replace("%MIRROR%", &mirror_url);
    let snapshot = REAL_PAGER
        .replace_all(&fixture("listing_serial-hd.html"), "/page/x/")
        .into_owned();
    let serial_pager = pager(&[
        "/serial-hd/page/2/",
        "https://021.ultadox.space/serial-hd/page/3/",
    ]);
    let listings: BTreeMap<String, String> = [
        ("/serial-hd/", format!("{snapshot}{serial_pager}")),
        (
            "/serial-hd/page/2/",
            wrap(&rows("serial-hd-2"), &serial_pager),
        ),
        ("/serial-hd/page/3/", wrap("", "")),
        ("/hd/", wrap(&rows("hd"), &pager(&["/hd/page/2/"]))),
        ("/rufilm/", wrap(&rows("rufilm"), "")),
        (
            "/webrips/",
            format!(
                "<html><body><h1>Технические работы</h1>{}</body></html>",
                pager(&["/webrips/page/7/"])
            ),
        ),
        ("/anime/", wrap(&rows("anime"), &pager(&["/anime/page/2/"]))),
        ("/anime/page/2/", wrap(&rows("anime-2"), "")),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let state = Mirror {
        listings: Arc::new(listings),
        snapshot: Arc::new(fixture("detail_serial.html")),
        counts: counts.clone(),
    };
    let app = axum::Router::new().fallback(mirror).with_state(state);
    tokio::spawn(async move { axum::serve(mirror_listener, app).await.unwrap() });

    let front_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front_url = format!("http://{}", front_listener.local_addr().unwrap());
    let state = Front {
        mirror: mirror_url.clone(),
        counts,
    };
    let app = axum::Router::new().fallback(front).with_state(state);
    tokio::spawn(async move { axum::serve(front_listener, app).await.unwrap() });
    (front_url, mirror_url)
}

fn config(host: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.ultradox.host = host.into();
    cfg.trackers.ultradox.parse_delay = 0;
    cfg
}

fn setup(cfg: ulov_config::Config, db: Arc<Db>, data: &Path) -> Arc<Cron> {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db, fetcher, data);
    cron.ctx().set_local_zone(golden_zone());
    cron
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    (dir, path)
}

async fn run(cron: &Cron, op: &str, query: &str) -> ulov_cron::Reply {
    cron.run("ultradox", op, &parse_query(query)).await.unwrap()
}

/// Бакеты в виде эталона, как `ultradoxDump`.
fn dump(
    db: &Arc<Db>,
    front: &str,
    mirror: &str,
    start: jiff::Timestamp,
) -> serde_json::Map<String, Value> {
    db.save_changes_to_file_now().unwrap();
    let moscow = TimeZone::get("Europe/Moscow").unwrap();
    let today = start.to_zoned_datetime(moscow.clone()).date();
    let yesterday = today.yesterday().unwrap();
    let mut out = serde_json::Map::new();
    for key in db.master_entries().into_keys() {
        let bucket = db.open_read_no_cache(&key).unwrap();
        let raw = serde_json::to_string(&bucket)
            .unwrap()
            .replace(mirror, "http://MIRROR")
            .replace(front, "http://HOST");
        let mut rows: serde_json::Map<String, Value> = serde_json::from_str(&raw).unwrap();
        for row in rows.values_mut() {
            if row["updateTime"].as_str().is_some_and(|v| !v.is_empty()) {
                row["updateTime"] = json!("<now>");
            }
            if let Some(ts) = row["createTime"]
                .as_str()
                .and_then(|c| c.parse::<jiff::Timestamp>().ok())
            {
                let local = ts.to_zoned_datetime(moscow.clone());
                let hm = local.strftime("%H:%M").to_string();
                if local.date() == today {
                    row["createTime"] = json!(format!("<today {hm}>"));
                } else if local.date() == yesterday {
                    row["createTime"] = json!(format!("<yesterday {hm}>"));
                }
            }
            for field in ["voices", "languages"] {
                if let Some(values) = row.get_mut(field).and_then(Value::as_array_mut) {
                    values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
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
        serde_json::from_slice(&std::fs::read(data.join("temp/ultradox_taskParse.json")).unwrap())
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

fn without_text(body: &Value) -> Value {
    let mut body = body.clone();
    body.as_object_mut().unwrap().remove("text");
    body
}

fn assert_parse(reply: &ulov_cron::Reply, want: &Value, name: &str) {
    assert_eq!(reply.status, 200, "{name}: {}", reply.body);
    assert_eq!(without_text(&reply.body), *want, "{name}");
    assert_eq!(
        reply.body["text"],
        format!(
            "fetched={} +{} ~{} ={} failed={}",
            want["fetched"], want["added"], want["updated"], want["skipped"], want["failed"]
        ),
        "{name}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let want = golden();
    let counts = Arc::new(Mutex::new(Counts::default()));
    let (front, mirror) = serve_site(counts.clone()).await;
    let take = |op: &str| {
        let got = counts.lock().unwrap().take();
        assert_eq!(got, want["requests"][op], "requests of {op}");
    };
    let (_dir, data) = tmp();
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::write(data.join("temp/ultradox_taskParse.json"), PLANTED_TASKS).unwrap();
    let cfg = config(&format!("{front}/"));
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let cron = setup(cfg.clone(), db.clone(), &data);
    let start = jiff::Timestamp::now();

    assert!(cron.has_route("ultradox", "parse"));
    assert_parse(&run(&cron, "parse", "").await, &want["first"], "first");
    {
        let c = counts.lock().unwrap();
        let log: Vec<Value> = c.log.iter().map(|p| json!(p)).collect();
        assert_eq!(Value::Array(log), want["firstLog"]);
        assert_eq!(json!(c.headers), want["headers"]);
    }
    take("first");
    assert_parse(&run(&cron, "parse", "").await, &want["second"], "second");
    take("second");
    assert_parse(
        &run(&cron, "parse", "page=2").await,
        &want["page2"],
        "page2",
    );
    take("page2");

    let reply = run(&cron, "updatetasksparse", "").await;
    assert_eq!(reply.raw.as_deref(), want["updatetasksparse"].as_str());
    take("updatetasksparse");
    let reply = run(&cron, "parselatest", "pages=2").await;
    assert_eq!(
        reply.body,
        json!({"status": "ok", "text": want["parselatest"]})
    );
    take("parselatest");
    let reply = run(&cron, "parsealltask", "").await;
    assert_eq!(
        reply.body,
        json!({"status": "ok", "text": want["parsealltask"]})
    );
    take("parsealltask");
    let reply = run(&cron, "parsealltask", "force=true").await;
    assert_eq!(reply.body, json!({"status": "ok", "text": want["forced"]}));
    take("forced");
    assert_eq!(tasks_after(&data), want["tasks"]);

    // Без задач, своя Data/temp и та же база.
    let (_fresh_dir, fresh) = tmp();
    let latest = setup(cfg.clone(), db.clone(), &fresh);
    let reply = run(&latest, "parselatest", "pages=0").await;
    assert_eq!(
        reply.body,
        json!({"status": "ok", "text": want["freshLatest"]})
    );
    take("freshLatest");
    let all_dir = fresh.join("all");
    let all = setup(cfg.clone(), db.clone(), &all_dir);
    let reply = run(&all, "parsealltask", "").await;
    assert_eq!(
        reply.body,
        json!({"status": "ok", "text": want["freshAll"]})
    );
    take("freshAll");
    assert_eq!(tasks_after(&all_dir), want["freshTasks"]);

    let missing = setup(config("  "), db.clone(), &fresh);
    let reply = run(&missing, "parse", "").await;
    assert_eq!(without_text(&reply.body), want["missing"]);

    let got = dump(&db, &front, &mirror, start);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(rows), "bucket {key}");
    }
}

#[test]
fn golden_covers_relative_dates_and_the_mirror() {
    // Сверка выше что-то доказывает, только если эталон держит строки
    // «Сегодня»/«Вчера», адрес с абсолютной ссылки и записи от RECORD_HOST.
    let value = golden();
    let rows: Vec<&Value> = value["buckets"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|b| b.as_object().unwrap().values())
        .collect();
    let has = |f: &dyn Fn(&Value) -> bool| rows.iter().any(|r| f(r));
    assert!(has(&|r| r["createTime"]
        .as_str()
        .unwrap()
        .starts_with("<today ")));
    assert!(has(&|r| r["createTime"]
        .as_str()
        .unwrap()
        .starts_with("<yesterday ")));
    assert!(has(&|r| r["url"]
        .as_str()
        .unwrap()
        .starts_with("http://MIRROR/")));
    assert!(has(&|r| r["url"]
        .as_str()
        .unwrap()
        .starts_with("https://ultradox.onl/")));
    assert!(
        !rows
            .iter()
            .any(|r| r["url"].as_str().unwrap().contains("HOST"))
    );
}
