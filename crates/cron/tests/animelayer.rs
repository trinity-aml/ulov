//! animelayer: `/cron/animelayer/parse` против поддельного HTTPS-сайта и
//! сверка с настоящим Go-парсером (`tests/golden/animelayer.json`,
//! `tools/cron-golden/animelayer.go`): ответы, запросы, заголовки, форма
//! входа, сохранённая сессия и база.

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

#[path = "support/tls.rs"]
mod tls;

#[path = "support/pauses.rs"]
mod pauses;
use pauses::pages_and_pauses;

#[path = "support/voices.rs"]
mod voices;

const NAVIGATION_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";
const CHROME_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

const HEADER_NAMES: [&str; 5] = ["Accept", "Content-Type", "Cookie", "Referer", "User-Agent"];

const ROW: &str = r#"<li class="torrent-item torrent-item-medium panel">"#;

const MEMBER: &str =
    r#"<div class="profile-menu"><a rel="nofollow" href="/auth/logout/">Выход</a></div>"#;

static ANON_BLOCK: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?s)<!-- noindex -->.*?<!--/noindex-->").unwrap());
static DOWNLOAD: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^/torrent/([a-zA-Z0-9]+)/download/$").unwrap());
static COOLDOWN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"retry in [0-9ms]+").unwrap());

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/animelayer")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/animelayer.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("the local animelayer must not need the browser");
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

/// `.torrent` раздачи, как `animelayerTorrent`.
fn torrent(id: &str) -> Vec<u8> {
    let sum: usize = id.bytes().map(usize::from).sum();
    let ann = "http://tracker.example.org:2710/announce";
    let name = format!("animelayer-{id}");
    let info = |body: &str| {
        format!(
            "d8:announce{}:{ann}4:infod{body}4:name{}:{name}ee",
            ann.len(),
            name.len()
        )
        .into_bytes()
    };
    match id {
        "b03" | "b04" => info(""),
        "b05" => info("5:filesld6:lengthi1048576e4:pathl1:aeed6:lengthi1048576e4:pathl1:beee"),
        "b07" => info("6:lengthi-5e"),
        _ => info(&format!("6:lengthi{}e", sum * 1_048_576)),
    }
}

#[derive(Default)]
struct Site {
    login: String,
    session: String,
    issued: u32,
    cfg_cookie: bool,
    gate: bool,
    anon_page2: bool,
    maint: &'static str,
    outage: bool,
    rename: bool,
    extra: bool,
    listing: i64,
    download: i64,
    topic: i64,
    logins: i64,
    other: i64,
    log: Vec<String>,
    headers: BTreeMap<String, BTreeMap<String, String>>,
    forms: Vec<BTreeMap<String, String>>,
    /// Запросы вперемешку с паузами (`the_delay_and_a_lost_magnet`).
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
        let out = json!({"listing": self.listing, "download": self.download, "topic": self.topic,
            "login": self.logins, "other": self.other});
        (
            self.listing,
            self.download,
            self.topic,
            self.logins,
            self.other,
        ) = (0, 0, 0, 0, 0);
        out
    }

    fn member(&self, h: &HeaderMap) -> bool {
        let c = h
            .get(header::COOKIE)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default();
        (!self.session.is_empty() && c.contains(&format!("layer_hash={}", self.session)))
            || (self.cfg_cookie && c.contains("layer_hash=cfg"))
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
    s.pauses.request(uri.to_string());
    let path = uri.path();
    if path == "/torrents/anime/" {
        s.listing += 1;
        s.note("listing", &headers);
        let q = parse_query(uri.query().unwrap_or(""));
        let n = match q.get("page") {
            p if p.is_empty() => "1".to_string(),
            p => p,
        };
        if n == s.maint {
            return status(
                StatusCode::OK,
                "<html><body>Технические работы</body></html>",
            );
        }
        let mut page = match n.as_str() {
            "1" => {
                let mut body = app.snapshot.to_string();
                if s.rename {
                    body = body.replacen(
                        "Старик из деревни становится Святым мечом 2 (1—8)",
                        "Старик из деревни становится Святым мечом 2 (1—9)",
                        1,
                    );
                }
                if s.extra {
                    body = body
                        .replacen("</i>&nbsp;8\t\t<span", "</i>&nbsp;9\t\t<span", 1)
                        .replacen("</i>&nbsp;27\t\t<span", "</i>&nbsp;28\t\t<span", 1);
                    let parts: Vec<&str> = body.splitn(3, ROW).collect();
                    body = format!(
                        "{}{ROW}{}{}{ROW}{}",
                        parts[0], parts[1], app.blocks["extra"], parts[2]
                    );
                }
                body
            }
            "2" => {
                if s.outage {
                    return status(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "<html><body>503</body></html>",
                    );
                }
                if s.anon_page2 {
                    member = false;
                }
                app.blocks["p2"].clone()
            }
            "3" => app.blocks["p3"].clone(),
            _ => return status(StatusCode::NOT_FOUND, "<html><body>404</body></html>"),
        };
        if member {
            page = ANON_BLOCK.replace_all(&page, MEMBER).into_owned();
        }
        return ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], page).into_response();
    }
    if let Some(m) = DOWNLOAD.captures(path) {
        s.download += 1;
        s.note("download", &headers);
        let id = m[1].to_string();
        return match id.as_str() {
            _ if !member => (
                StatusCode::FOUND,
                [(header::LOCATION, format!("/torrent/{id}/"))],
            )
                .into_response(),
            _ if s.gate => status(
                StatusCode::OK,
                "<!DOCTYPE html><html><body>Раздача</body></html>",
            ),
            "b01" => status(StatusCode::NOT_FOUND, ""),
            "b02" => status(StatusCode::OK, "Error: file not found"),
            "b06" => status(StatusCode::OK, ""),
            _ => (
                [(header::CONTENT_TYPE, "application/x-bittorrent")],
                torrent(&id),
            )
                .into_response(),
        };
    }
    if path.starts_with("/torrent/") {
        s.topic += 1;
        return status(
            StatusCode::OK,
            "<!DOCTYPE html><html><body>Раздача</body></html>",
        );
    }
    if path == "/auth/login/" {
        s.logins += 1;
        s.note("login", &headers);
        let form = parse_query(&String::from_utf8_lossy(&body));
        let mut seen = BTreeMap::from([("method".to_string(), method.to_string())]);
        for k in ["login", "password"] {
            if form.has(k) {
                seen.insert(k.to_string(), form.get(k));
            }
        }
        s.forms.push(seen);
        s.issued += 1;
        let n = s.issued;
        let mut h = HeaderMap::new();
        let mut add = |v: String| h.append(header::SET_COOKIE, v.parse().unwrap());
        match s.login.as_str() {
            "ok" | "partial" => {
                add(format!("layer_hash=h{n}; path=/; HttpOnly"));
                if s.login == "ok" {
                    add("layer_id=7; path=/".into());
                    add(format!("PHPSESSID=s{n}; path=/"));
                }
                s.session = format!("h{n}");
            }
            "folded" => {
                add(format!("layer_hash=h{n}, layer_id=7; path=/"));
                s.session = format!("h{n}");
            }
            _ => {
                add("PHPSESSID=guest; path=/".into());
                return (h, "<html><body>Неверный пароль</body></html>").into_response();
            }
        }
        h.insert(header::LOCATION, "/".parse().unwrap());
        return (StatusCode::FOUND, h).into_response();
    }
    s.other += 1;
    status(StatusCode::OK, "<html><body>index</body></html>")
}

async fn serve_site(site: Arc<Mutex<Site>>) -> String {
    let app = App {
        site,
        blocks: Arc::new(blocks(&fixture("synthetic_rows.html"))),
        snapshot: Arc::new(fixture("listing_anime_anon.html")),
    };
    tls::serve(axum::Router::new().fallback(handle).with_state(app)).await
}

fn config(host: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.animelayer;
    ts.host = host.into();
    ts.alias.clear();
    ts.parse_delay = 0;
    ts.insecure_skip_verify = true;
    ts.cookie.clear();
    ts.login.u.clear();
    ts.login.p.clear();
    cfg
}

fn login_config(host: &str) -> ulov_config::Config {
    let mut cfg = config(host);
    cfg.trackers.animelayer.login.u = "user".into();
    cfg.trackers.animelayer.login.p = "pa ss&wörd".into();
    cfg
}

fn setup(cfg: ulov_config::Config, db: Arc<Db>, data: &Path) -> (Arc<Cron>, Arc<Fetcher>) {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db, fetcher.clone(), data);
    // Даты списка — полночь в местной зоне; эталон снят в +03:00.
    cron.ctx()
        .set_local_zone(jiff::tz::TimeZone::fixed(jiff::tz::offset(3)));
    (cron, fetcher)
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    (dir, path)
}

/// Хосты сайтов — `HOST` и `ALIAS`, как у генератора.
fn mask(s: &str, host: &str, alias: &str) -> String {
    let h = |u: &str| u.trim_start_matches("https://").to_string();
    s.replace(&h(alias), "ALIAS").replace(&h(host), "HOST")
}

/// `maxpage` — `None`: без параметра, по умолчанию 1.
async fn parse(cron: &Cron, maxpage: Option<i64>, host: &str, alias: &str) -> Value {
    let query = maxpage.map(|m| format!("maxpage={m}")).unwrap_or_default();
    let r = cron
        .run("animelayer", "parse", &parse_query(&query))
        .await
        .unwrap();
    let mut body = r.body;
    if let Some(e) = body["error"].as_str() {
        body["error"] = json!(mask(&COOLDOWN.replace_all(e, "retry in <d>"), host, alias));
    }
    json!({"code": r.status, "body": body})
}

/// Бакеты в виде эталона, как `dumpBuckets` и обработка в `animelayerGolden`.
fn dump(db: &Arc<Db>, host: &str, alias: &str, start: GoTime) -> serde_json::Map<String, Value> {
    db.save_changes_to_file_now().unwrap();
    let year = format!(
        "{}-",
        jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(3)))
            .year()
    );
    let mut out = serde_json::Map::new();
    for key in db.master_entries().into_keys() {
        let b = db.open_read_no_cache(&key).unwrap();
        let raw = serde_json::to_string(&b)
            .unwrap()
            .replace(host, "http://HOST")
            .replace(alias, "http://ALIAS");
        let mut rows: serde_json::Map<String, Value> = serde_json::from_str(&raw).unwrap();
        for row in rows.values_mut() {
            if row["updateTime"].as_str().is_some_and(|u| !u.is_empty()) {
                row["updateTime"] = json!("<now>");
            }
            if let Some(c) = row["createTime"].as_str().map(str::to_string) {
                if gotime::parse_rfc3339_strict(&c).is_some_and(|t| t >= start) {
                    row["createTime"] = json!("<now>");
                } else if let Some(rest) = c.strip_prefix(&year) {
                    row["createTime"] = json!(format!("YEAR-{rest}"));
                }
            }
            if let Some(m) = row["magnet"].as_str().map(str::to_string) {
                row["magnet"] = json!(mask(&m, host, alias));
            }
        }
        out.insert(key, Value::Object(rows));
    }
    out
}

/// Осознанное отличие заголовков от Go: форма входа уходит через общий
/// `Fetcher` с заголовками Chrome, а не отдельным `http.Client` с
/// сокращённым User-Agent.
fn go_headers(mut want: Value) -> Value {
    if let Some(h) = want.get_mut("login") {
        h["Accept"] = json!(NAVIGATION_ACCEPT);
        h["User-Agent"] = json!(CHROME_UA);
    }
    want
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    voices::translate("animelayer", &mut want);
    let site = Arc::new(Mutex::new(Site::default()));
    let host = serve_site(site.clone()).await;
    let alias = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let db = Arc::new(Db::new(config(&host), &data));
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let start = GoTime::from_unix(i64::try_from(secs).unwrap(), 0);

    let mut replies = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    macro_rules! go {
        ($name:expr, $cron:expr, $maxpage:expr) => {{
            replies.insert(
                $name.into(),
                parse($cron, Some($maxpage), &host, &alias).await,
            );
            requests.insert($name.into(), site.lock().unwrap().take());
        }};
    }
    let flag = |f: &dyn Fn(&mut Site)| f(&mut site.lock().unwrap());
    let take_headers = || {
        let h = std::mem::take(&mut site.lock().unwrap().headers);
        let raw = mask(&serde_json::to_string(&h).unwrap(), &host, &alias);
        serde_json::from_str::<Value>(&raw).unwrap()
    };
    let mut saved = serde_json::Map::new();

    let (missing, _) = setup(config(&host), db.clone(), &data);
    assert!(missing.has_route("animelayer", "parse"));
    assert!(!missing.has_route("animelayer", "parselatest"));
    go!("missing", &missing, 1);
    let mut nopass = config(&host);
    nopass.trackers.animelayer.login.u = "user".into();
    go!("nopass", &setup(nopass, db.clone(), &data).0, 1);
    let mut disabled = login_config(&host);
    disabled.disable_trackers = vec![" AnimeLayer ".into()];
    go!("disabled", &setup(disabled, db.clone(), &data).0, 1);

    let (_d1, reject_dir) = tmp();
    flag(&|s| s.login = "reject".into());
    let (rejected, reject_fetcher) = setup(login_config(&host), db.clone(), &reject_dir);
    go!("login_reject", &rejected, 1);
    go!("cooldown", &rejected, 1);
    saved.insert(
        "reject".into(),
        json!(reject_fetcher.sessions().load_auth("127.0.0.1").0),
    );

    let (_d2, first_dir) = tmp();
    flag(&|s| {
        s.login = "ok".into();
        s.headers.clear();
    });
    let (p, first_fetcher) = setup(login_config(&host), db.clone(), &first_dir);
    go!("first", &p, 1);
    let first_log = site.lock().unwrap().log.clone();
    assert_eq!(json!(first_log), want["firstLog"]);
    assert_eq!(take_headers(), go_headers(want["headers"].clone()));
    go!("second", &p, 5);
    flag(&|s| s.rename = true);
    go!("renamed", &p, 1);
    saved.insert(
        "first".into(),
        json!(first_fetcher.sessions().load_auth("127.0.0.1").0),
    );

    // Сохранённая сессия читается при запуске. Хранилище пишет файл с
    // задержкой; при остановке процесса — сразу.
    first_fetcher.sessions().flush();
    let (reloaded, reloaded_fetcher) = setup(login_config(&host), db.clone(), &first_dir);
    go!("saved", &reloaded, 0);
    assert_eq!(take_headers(), go_headers(want["savedHeaders"].clone()));
    flag(&|s| s.session.clear());
    // Без maxpage — одна страница; у Go здесь maxpage=1.
    replies.insert(
        "expired".into(),
        parse(&reloaded, None, &host, &alias).await,
    );
    requests.insert("expired".into(), site.lock().unwrap().take());
    flag(&|s| s.anon_page2 = true);
    go!("anon_mid", &reloaded, 2);
    flag(&|s| {
        s.anon_page2 = false;
        s.extra = true;
        s.gate = true;
    });
    go!("gated", &reloaded, 1);
    saved.insert(
        "gated".into(),
        json!(reloaded_fetcher.sessions().load_auth("127.0.0.1").0),
    );
    flag(&|s| s.gate = false);
    go!("after_gate", &reloaded, 1);
    flag(&|s| s.outage = true);
    go!("outage", &reloaded, 2);
    flag(&|s| {
        s.outage = false;
        s.maint = "2";
    });
    go!("maint_p2", &reloaded, 2);
    flag(&|s| s.maint = "1");
    go!("maint_p1", &reloaded, 1);
    flag(&|s| s.maint = "");

    let (_d3, folded_dir) = tmp();
    flag(&|s| s.login = "folded".into());
    let (folded, folded_fetcher) = setup(login_config(&host), db.clone(), &folded_dir);
    go!("folded", &folded, 1);
    saved.insert(
        "folded".into(),
        json!(folded_fetcher.sessions().load_auth("127.0.0.1").0),
    );
    let (_d4, partial_dir) = tmp();
    flag(&|s| s.login = "partial".into());
    go!(
        "partial",
        &setup(login_config(&host), db.clone(), &partial_dir).0,
        1
    );

    let (_d5, cookie_dir) = tmp();
    flag(&|s| {
        s.login = "ok".into();
        s.cfg_cookie = true;
        s.headers.clear();
    });
    let mut with_cookie = login_config(&host);
    with_cookie.trackers.animelayer.cookie = " layer_hash=cfg;layer_id=1 ".into();
    let (configured, _) = setup(with_cookie, db.clone(), &cookie_dir);
    go!("config_cookie", &configured, 1);
    assert_eq!(take_headers(), go_headers(want["cookieHeaders"].clone()));
    flag(&|s| s.anon_page2 = true);
    go!("config_anon_mid", &configured, 2);
    flag(&|s| {
        s.anon_page2 = false;
        s.cfg_cookie = false;
    });
    go!("config_dead", &configured, 1);
    let mut no_host = config("");
    no_host.trackers.animelayer.cookie = "layer_hash=cfg".into();
    go!("no_host", &setup(no_host, db.clone(), &cookie_dir).0, 1);
    flag(&|s| s.cfg_cookie = true);
    let mut bare = config(host.trim_start_matches("https://"));
    bare.trackers.animelayer.cookie = "layer_hash=cfg".into();
    go!("bare_host", &setup(bare, db.clone(), &cookie_dir).0, 1);
    flag(&|s| s.cfg_cookie = false);

    let (_d6, alias_dir) = tmp();
    let mut with_alias = login_config(&host);
    with_alias.trackers.animelayer.alias = alias.clone();
    go!("alias", &setup(with_alias, db.clone(), &alias_dir).0, 1);

    let forms = site.lock().unwrap().forms.clone();
    assert_eq!(json!(forms), want["forms"]);
    for (name, reply) in want["replies"].as_object().unwrap() {
        assert_eq!(replies.get(name), Some(reply), "reply {name}");
    }
    assert_eq!(replies.len(), want["replies"].as_object().unwrap().len());
    for (name, reqs) in want["requests"].as_object().unwrap() {
        assert_eq!(requests.get(name), Some(reqs), "requests {name}");
    }
    assert_eq!(Value::Object(saved), want["saved"]);

    let got = dump(&db, &host, &alias, start);
    let expected = want["buckets"].as_object().unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (key, rows) in expected {
        assert_eq!(got.get(key), Some(&without_trackers(rows)), "bucket {key}");
    }
}

/// Эталон без адресов трекеров в magnet: Go-шный animelayer публикует анонс
/// с личным ключом, здесь он вырезается (осознанное отличие).
fn without_trackers(rows: &Value) -> Value {
    let mut rows = rows.clone();
    for row in rows.as_object_mut().unwrap().values_mut() {
        if let Some(m) = row["magnet"].as_str() {
            let cut = m.find("&tr=").unwrap_or(m.len());
            row["magnet"] = json!(m[..cut].to_string());
        }
    }
    rows
}

#[test]
fn golden_covers_the_edges() {
    // Сверка выше что-то доказывает, только если эталон держит строки без
    // года (текущий год), с годом, через alias, размер из строки и из
    // `.torrent`, и раздачи без magnet не попали в базу.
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
        .starts_with("YEAR-")));
    assert!(has(&|r| r["createTime"]
        .as_str()
        .unwrap()
        .starts_with("2013-")));
    assert!(has(&|r| r["url"]
        .as_str()
        .unwrap()
        .starts_with("http://ALIAS/")));
    assert!(has(&|r| r["sizeName"] == "3 ТБ"));
    assert!(has(&|r| r["sizeName"] == "2.00 MB"));
    assert!(rows.iter().all(|r| {
        r["magnet"]
            .as_str()
            .unwrap()
            .starts_with("magnet:?xt=urn:btih:")
    }));
    // Иначе `without_trackers` ничего бы не вырезал.
    assert!(has(&|r| r["magnet"].as_str().unwrap().contains("&tr=")));
    for missing in [
        "/b01/", "/b02/", "/b04/", "/b06/", "/A0F/", "/a07/", "/a17/",
    ] {
        assert!(
            !has(&|r| r["url"].as_str().unwrap().contains(missing)),
            "{missing}"
        );
    }
    // Отказ скачивания посреди страницы оборвал обход: сиды строки до него
    // записаны, строки после — нет, и следующий прогон обновляет только её.
    assert_eq!(value["replies"]["gated"]["body"]["status"], "work_login");
    assert_eq!(
        value["replies"]["after_gate"]["body"]["text"],
        "parsed=36 +1 ~1 =34 failed=0"
    );
    assert!(has(&|r| r["title"] == "Tom & Jerry / Том и Джерри [1080p]"));
}

/// Пауза — после каждой страницы, кроме последней; раздача без magnet в
/// базе качается заново. Эталон этого не видит: в нём пауза нулевая, а
/// раздач без magnet парсер не записывает.
#[tokio::test(flavor = "multi_thread")]
async fn the_delay_and_a_lost_magnet() {
    let site = Arc::new(Mutex::new(Site {
        cfg_cookie: true,
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let mut cfg = config(&host);
    cfg.trackers.animelayer.cookie = "layer_hash=cfg".into();
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let (cron, _) = setup(cfg.clone(), db.clone(), &data);
    assert_eq!(parse(&cron, Some(2), &host, &host).await["code"], 200);
    site.lock().unwrap().take();
    // Строки без размера и с битым `.torrent` качаются каждый раз.
    assert_eq!(parse(&cron, Some(2), &host, &host).await["code"], 200);
    let baseline = site.lock().unwrap().take()["download"].as_i64().unwrap();

    let url = format!("{host}/torrent/6a4fb783a3a552508508aa82/");
    let key = db
        .master_entries()
        .into_keys()
        .find(|k| db.open_read(k).unwrap().contains_key(&url))
        .unwrap();
    let mut bucket = db.open_read(&key).unwrap();
    let row = bucket.get_mut(&url).unwrap().as_mut().unwrap();
    let magnet = Arc::make_mut(row)
        .insert("magnet".into(), json!(""))
        .unwrap();
    db.save_bucket(&key, bucket, GoTime::now());

    cfg.trackers.animelayer.parse_delay = 700;
    let (slow, _) = setup(cfg, db.clone(), &data);
    let log = site.lock().unwrap().pauses.clone();
    log.take();
    slow.ctx().record_pauses(log.clone());
    let reply = parse(&slow, Some(2), &host, &host).await;
    assert_eq!(reply["code"], 200, "{reply}");
    // Перед обходом страницу 1 читает ещё и проверка куки.
    let page = "/torrents/anime/";
    assert_eq!(
        pages_and_pauses(log.take(), |l| l.starts_with(page)),
        [page, page, "pause 700", "/torrents/anime/?page=2"]
    );
    assert_eq!(site.lock().unwrap().take()["download"], json!(baseline + 1));
    let saved = db.open_read(&key).unwrap()[&url].clone().unwrap();
    assert_eq!(saved["magnet"], magnet);
}
