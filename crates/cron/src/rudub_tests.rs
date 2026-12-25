//! Разбор на урезанных снимках сайта (2026-12-25) и обход против поддельного:
//! зеркала, перенос прежних записей, повторы, отказы.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde_json::json;
use ulov_config::Config;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::seasonfilter::{SeriesMark, series_mark};
use ulov_filedb::{Db, Torrent};

use super::*;
use crate::pauses::PauseLog;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rudub")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn card(id: &str, day: &str, meta: &str) -> Card {
    Card {
        id: id.into(),
        day: day.into(),
        meta: meta.into(),
    }
}

#[test]
fn the_catalogue_snapshot() {
    assert_eq!(
        parse_catalogue(&fixture("serials.html")),
        [
            card("56140", "2026-12-25", "2026 · 1 сезон, 3 серии"),
            card("45749", "2026-12-25", "2023 · 4 сезон, 8 серий"),
            card("56055", "2026-12-25", "2026 · 1 сезон, 10 серий"),
            card("55426", "2026-12-21", "2026 · 38 сезон, 12 серий"),
        ]
    );
    // Страница раздачи и rudub.site — не каталог.
    assert!(parse_catalogue(&fixture("article_55426.html")).is_empty());
    assert!(parse_catalogue(&fixture("mirror.html")).is_empty());
}

#[test]
fn the_season_page_snapshot() {
    let html = fixture("article_55426.html");
    let r = parse_release(&html, "55426").unwrap();
    assert_eq!(
        r,
        Release {
            name: "Симпсоны".into(),
            original: "The Simpsons".into(),
            season: 38,
            episodes: 12,
            total: 15,
            year: 2026,
            torrents: vec![Link {
                quality: 1080,
                path: "/dl/55426/1080/".into()
            }],
        }
    );
    assert_eq!(
        release_title(&r, 1080),
        "Симпсоны / The Simpsons / 38 сезон (1-12 из 15) [2026, 1080p]"
    );
    // Ссылки другой раздачи не берутся.
    assert!(parse_release(&html, "1").unwrap().torrents.is_empty());
}

#[test]
fn the_special_page_snapshot() {
    let r = parse_release(&fixture("article_55051.html"), "55051").unwrap();
    assert_eq!((r.season, r.episodes, r.total, r.year), (0, 0, 0, 2026));
    assert_eq!(
        release_title(&r, 1080),
        "Симпсоны: Жёлтое зеркало / The Simpsons: Yellow Mirror [2026, 1080p]"
    );
}

fn article(h1: &str, original: &str, season: &str, links: &str) -> String {
    format!(
        r#"<h1 class="x">{h1}</h1><div class="page__original-title">{original}</div>
<div class="page__season-text">{season}<span class="s" hidden>9 серий из 9</span></div>{links}"#
    )
}

#[test]
fn headings_episodes_and_links() {
    let title = |h1: &str, original: &str, season: &str| {
        parse_release(&article(h1, original, season, ""), "1").map(|r| release_title(&r, 1080))
    };
    for (h1, original, season, want) in [
        (
            "Ван &amp; Пис &mdash; 2 сезон (2024)",
            " One &amp; Piece ",
            "2 сезон, 1 серия из 8 ",
            "Ван & Пис / One & Piece / 2 сезон (1 из 8) [2024, 1080p]",
        ),
        // Тире и скобки внутри имени остаются.
        (
            "Дом — 2 — 3 сезон (2020)",
            "House (US)",
            "3 сезон, 24 серии",
            "Дом — 2 / House (US) / 3 сезон (1-24 из 24) [2020, 1080p]",
        ),
        (
            "Имя&nbsp;<i>тут</i>\n  (Второе) — 1 сезон",
            "",
            "",
            "Имя тут (Второе) / 1 сезон [1080p]",
        ),
        ("1923", "1923", "", "1923 [1080p]"),
        // Вышло больше, чем обещано.
        (
            "А — 1 сезон (2020)",
            "B",
            "1 сезон, 9 серий из 8",
            "А / B / 1 сезон (1-9 из 9) [2020, 1080p]",
        ),
    ] {
        assert_eq!(title(h1, original, season).as_deref(), Some(want), "{h1}");
    }
    assert_eq!(title(" ", "X", ""), None);
    assert_eq!(parse_release("<p>404</p>", "1"), None);

    let links = r#"<a href="/dl/7/720/">720p</a><a class="b" href="https://x/dl/7/uhd" rel="n">4K</a>
<a href="/dl/7/1080/">1080p</a><a href="/dl/7/1080b/">1080p</a><a href="/dl/7/xvid/">XviD</a>"#;
    let r = parse_release(&article("А", "", "", links), "7").unwrap();
    let got: Vec<_> = r
        .torrents
        .iter()
        .map(|l| (l.quality, l.path.as_str()))
        .collect();
    assert_eq!(got, [(2160, "/dl/7/uhd"), (1080, "/dl/7/1080/")]);
}

#[test]
fn the_mirror_page() {
    assert_eq!(
        mirror_from_page(&fixture("mirror.html")).as_deref(),
        Some("https://ru2.rudub.work")
    );
    let page = |href: &str| {
        mirror_from_page(&format!(
            r#"<a href="https://no.example/">x</a><p class="a rdb-mirror"><a target="_blank" href="{href}">z</a>"#
        ))
    };
    assert_eq!(
        page("HTTP://R5.Rudub.World").as_deref(),
        Some("http://r5.rudub.world")
    );
    assert_eq!(
        page("http://127.0.0.1:81/x?y").as_deref(),
        Some("http://127.0.0.1:81")
    );
    for bad in [
        "/",
        "javascript:x",
        "https://u:p@rudub.work/",
        "https://rudub.work?x",
    ] {
        assert_eq!(page(bad), None, "{bad}");
    }
}

#[test]
fn days_and_limits() {
    let utc = |s: &str| gotime::format_rfc3339_utc(parse_day(s));
    assert_eq!(utc("2024-02-29"), "2024-02-29T00:00:00Z");
    for bad in [
        "",
        "2026-02-29",
        "2026-13-01",
        "2026-00-10",
        "2026-01-00",
        "0000-01-01",
    ] {
        let day = parse_day(bad).unix_nanos();
        let gap = GoTime::now().unix_nanos() - day;
        assert!((0..60_000_000_000).contains(&gap), "{bad}");
    }
    assert_eq!([-1, 0, 1, 100, 101].map(clamp_limit), [10, 10, 1, 100, 100]);
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("rudub must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

type Pages = BTreeMap<String, (u16, Vec<u8>)>;

/// Поддельный сайт: путь → (код, тело). `redirect` — как rudub.world: все
/// пути уходят на другой адрес.
#[derive(Clone, Default)]
struct Site {
    pages: Arc<Mutex<Pages>>,
    log: Arc<Mutex<Vec<String>>>,
    redirect: Arc<Mutex<String>>,
}

impl Site {
    async fn start() -> (Site, String) {
        let site = Site::default();
        let s = site.clone();
        let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let s = s.clone();
            async move { s.answer(&uri, &headers) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (site, url)
    }

    fn answer(&self, uri: &Uri, headers: &HeaderMap) -> Response {
        let to = self.redirect.lock().unwrap().clone();
        if !to.is_empty() {
            return Redirect::temporary(&format!("{to}{uri}")).into_response();
        }
        let header = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("-");
        let mut line = uri.to_string();
        if line.starts_with("/dl/") {
            let referer = header("referer").splitn(4, '/').nth(3).unwrap_or("-");
            line.push_str(&format!(" referer=/{referer}"));
        }
        if header("cookie") != "-" {
            line.push_str(&format!(" cookie={}", header("cookie")));
        }
        self.log.lock().unwrap().push(line);
        match self.pages.lock().unwrap().get(uri.path()) {
            Some((code, body)) => {
                (StatusCode::from_u16(*code).unwrap(), body.clone()).into_response()
            }
            None => (StatusCode::NOT_FOUND, "<html>404</html>").into_response(),
        }
    }

    fn put(&self, path: &str, code: u16, body: impl Into<Vec<u8>>) {
        self.pages
            .lock()
            .unwrap()
            .insert(path.into(), (code, body.into()));
    }

    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    /// Карточки каталога: (номер, день, что под названием).
    fn catalogue(&self, page: i64, cards: &[(&str, &str, &str)]) {
        let cards: String = cards
            .iter()
            .map(|(id, day, meta)| {
                format!(
                    r#"<div class="poster" data-release-day="{day}"><a href="https://ru2.rudub.work/article/{id}" itemprop="url">x</a><div class="poster__meta ws-nowrap">{meta}</div></div>"#
                )
            })
            .collect();
        let path = match page {
            1 => "/serials/".to_string(),
            n => format!("/serials/page/{n}/"),
        };
        self.put(&path, 200, format!("<html>{cards}</html>"));
    }

    fn article(&self, id: &str, h1: &str, original: &str, season: &str, slugs: &[&str]) {
        let links: String = slugs
            .iter()
            .map(|s| format!(r#"<a href="https://ru2.rudub.work/dl/{id}/{s}/">{s}p</a>"#))
            .collect();
        self.put(
            &format!("/article/{id}"),
            200,
            article(h1, original, season, &links),
        );
    }
}

fn torrent(name: &str, length: i64, announce: &str) -> Vec<u8> {
    format!(
        "d8:announce{}:{announce}4:infod6:lengthi{length}e4:name{}:{name}ee",
        announce.len(),
        name.len()
    )
    .into_bytes()
}

const ANNOUNCE: &str = "https://tr.rudub.space/announce.php";

struct Env {
    parser: Parser,
    ctx: Arc<Ctx>,
    dir: tempfile::TempDir,
}

impl Env {
    fn new(host: &str, mirror_page: &str) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::defaults();
        cfg.trackers.rudub.host = host.into();
        cfg.trackers.rudub.parse_delay = 0;
        let data = dir.path().join("Data");
        std::fs::create_dir_all(&data).unwrap();
        let db = Arc::new(Db::new(cfg.clone(), &data));
        let fetcher = Fetcher::new(cfg.clone(), &data, Arc::new(NoFlare));
        let ctx = Arc::new(Ctx::new(cfg, db, fetcher, data));
        ctx.set_config_path(dir.path().join("init.yaml"));
        std::fs::write(
            dir.path().join("init.yaml"),
            format!("# мой\nRudub:\n  host: \"{host}\" # адрес\n  parseDelay: 0\n"),
        )
        .unwrap();
        let parser = Parser {
            mirror_page: mirror_page.into(),
            ..Parser::new(ctx.clone())
        };
        Env { parser, ctx, dir }
    }

    fn config(&self, edit: impl FnOnce(&mut Config)) {
        let mut cfg = (*self.ctx.config()).clone();
        edit(&mut cfg);
        self.ctx.fetcher.update_config(cfg.clone());
        self.ctx.set_config(cfg);
    }

    fn yaml(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("init.yaml")).unwrap()
    }

    fn bucket(&self, name: &str, original: &str) -> Bucket {
        self.ctx
            .db
            .open_read_or_empty(&name_to_hash(name, original))
            .unwrap()
    }

    /// «статус fetched +added ~updated =skipped !failed».
    async fn run(&self, limit: i64) -> String {
        let (r, e) = match self.parser.parse(limit).await {
            Ok(r) => (r, String::new()),
            Err((r, e)) => (r, format!(" {e}")),
        };
        format!(
            "{} {} +{} ~{} ={} !{}{e}",
            r.status, r.fetched, r.added, r.updated, r.skipped, r.failed
        )
    }
}

fn text(t: &Torrent, k: &str) -> String {
    ulov_filedb::as_string(t.get(k)).into_owned()
}

/// Каталог из двух страниц: сериал в двух качествах, спецвыпуск, анонс.
fn fill(site: &Site) {
    site.catalogue(
        1,
        &[
            ("10", "2026-12-21", "2026 · 38 сезон, 12 серий"),
            ("11", "2026-08-26", "2026"),
        ],
    );
    site.catalogue(2, &[("12", "2026-08-01", "2026 · 1 сезон")]);
    site.article(
        "10",
        "Симпсоны — 38 сезон (2026)",
        "The Simpsons",
        "38 сезон, 12 серий из 15",
        &["2160", "1080", "720", "xvid"],
    );
    site.article(
        "11",
        "Симпсоны: Кино (2026)",
        "The Simpsons: Movie",
        "",
        &["1080"],
    );
    site.article("12", "Анонс — 1 сезон (2026)", "Soon", "1 сезон", &["720"]);
    site.put("/dl/10/2160/", 200, torrent("s38.2160", 32 << 30, ANNOUNCE));
    site.put("/dl/10/1080/", 200, torrent("s38.1080", 15 << 30, ANNOUNCE));
    site.put(
        "/dl/11/1080/",
        200,
        torrent("movie", 1 << 30, &format!("{ANNOUNCE}?passkey=secret")),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crawl_and_its_repeat() {
    let (site, host) = Site::start().await;
    fill(&site);
    let env = Env::new(&format!(" {host}/ "), "http://127.0.0.1:9/");
    assert_eq!(env.run(5).await, "ok 3 +3 ~0 =1 !0");
    assert_eq!(
        site.take_log(),
        [
            "/serials/",
            "/article/10",
            "/dl/10/2160/ referer=/article/10",
            "/dl/10/1080/ referer=/article/10",
            "/article/11",
            "/dl/11/1080/ referer=/article/11",
            "/serials/page/2/",
            "/article/12",
            "/serials/page/3/",
        ]
    );
    let b = env.bucket("Симпсоны", "The Simpsons");
    let urls: Vec<_> = b.keys().cloned().collect();
    assert_eq!(
        urls,
        [
            "https://rudub.world/article/10#1080p",
            "https://rudub.world/article/10#2160p"
        ]
    );
    let t = b[&urls[0]].as_ref().unwrap();
    assert_eq!(
        text(t, "title"),
        "Симпсоны / The Simpsons / 38 сезон (1-12 из 15) [2026, 1080p]"
    );
    assert_eq!(text(t, "sizeName"), "15.00 GB");
    assert_eq!(text(t, "createTime"), "2026-12-21T00:00:00Z");
    assert!(
        text(t, "magnet").ends_with("&dn=s38.1080&tr=https%3A%2F%2Ftr.rudub.space%2Fannounce.php")
    );
    assert_eq!(
        [&t["types"], &t["seasons"], &t["voices"], &t["languages"]],
        [
            &json!(["serial"]),
            &json!([38]),
            &json!(["RuDub"]),
            &json!(["rus"])
        ]
    );
    assert_eq!((&t["quality"], &t["relased"]), (&json!(1080), &json!(2026)));
    // По этой пометке раздачу узнаёт Sonarr.
    assert!(matches!(series_mark(t), Some(SeriesMark::Season(m)) if m == "S38E01-E12"));
    let uhd = b[&urls[1]].as_ref().unwrap();
    assert_eq!(uhd["quality"], json!(2160));

    let movie = env.bucket("Симпсоны: Кино", "The Simpsons: Movie");
    let t = movie["https://rudub.world/article/11#1080p"]
        .as_ref()
        .unwrap();
    assert_eq!(t["types"], json!(["movie"]));
    assert!(text(t, "magnet").ends_with("&dn=movie"), "passkey");

    // Ничего не поменялось — страницы раздач не запрашиваются.
    assert_eq!(env.run(2).await, "ok 3 +0 ~0 =3 !0");
    assert_eq!(site.take_log(), ["/serials/", "/serials/page/2/"]);

    // После перезапуска страницы читаются снова, а `.torrent` — нет.
    env.parser.seen().clear();
    assert_eq!(env.run(1).await, "ok 2 +0 ~0 =3 !0");
    assert_eq!(site.take_log(), ["/serials/", "/article/10", "/article/11"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn new_episodes_and_reuploads() {
    let (site, host) = Site::start().await;
    fill(&site);
    let env = Env::new(&host, "http://127.0.0.1:9/");
    env.run(1).await;
    site.take_log();
    let season = |site: &Site, day: &str, n: i64, data: &str| {
        site.catalogue(1, &[("10", day, &format!("2026 · 38 сезон, {n} серий"))]);
        site.article(
            "10",
            "Симпсоны — 38 сезон (2026)",
            "The Simpsons",
            &format!("38 сезон, {n} серий из 15"),
            &["1080"],
        );
        site.put("/dl/10/1080/", 200, torrent(data, 20 << 30, ANNOUNCE));
    };
    let get = |k: &str| {
        let b = env.bucket("Симпсоны", "The Simpsons");
        text(
            b["https://rudub.world/article/10#1080p"].as_ref().unwrap(),
            k,
        )
    };

    season(&site, "2026-12-21", 13, "thirteen");
    assert_eq!(env.run(1).await, "ok 1 +0 ~1 =0 !0");
    assert!(get("title").contains("(1-13 из 15)"));
    assert!(get("magnet").contains("&dn=thirteen&"));
    assert_eq!(get("sizeName"), "20.00 GB");

    // Серий столько же, а день новее: файл перезалит.
    season(&site, "2026-12-22", 13, "fixed");
    assert_eq!(env.run(1).await, "ok 1 +0 ~1 =0 !0");
    assert!(get("magnet").contains("&dn=fixed&"));
    assert_eq!(get("createTime"), "2026-12-22T00:00:00Z");

    // Пропавший magnet качается снова, хотя название и день прежние.
    let mut b = env.bucket("Симпсоны", "The Simpsons");
    let record = b.get_mut("https://rudub.world/article/10#1080p").unwrap();
    Arc::make_mut(record.as_mut().unwrap()).insert("magnet".into(), json!(" "));
    let key = name_to_hash("Симпсоны", "The Simpsons");
    env.ctx.db.save_bucket(&key, b, GoTime::now());
    env.parser.seen().clear();
    assert_eq!(env.run(1).await, "ok 1 +0 ~1 =0 !0");
    assert!(get("magnet").contains("&dn=fixed&"));
}

/// `details.php?id=N` прежнего сайта — та же раздача. Чужие записи с таким же
/// концом адреса и запись другого качества не трогаются.
#[tokio::test(flavor = "multi_thread")]
async fn old_records_move_to_the_new_address() {
    let (site, host) = Site::start().await;
    fill(&site);
    let env = Env::new(&host, "http://127.0.0.1:9/");
    let key = name_to_hash("Симпсоны", "The Simpsons");
    let mut b = Bucket::new();
    for (url, tracker, title) in [
        ("https://kinozal.tv/details.php?id=10", "kinozal", "1080p"),
        ("https://rudub.world/details.php?id=110", "rudub", "1080p"),
        (
            "https://rudub.world/details.php?id=10",
            "rudub",
            "Симпсоны (The Simpsons) Сезон 38 Серии 01-10 (HD1080p WEBRip)",
        ),
    ] {
        let t = json!({"trackerName": tracker, "url": url, "title": title, "name": "Симпсоны",
            "originalname": "The Simpsons", "magnet": "magnet:?xt=urn:btih:old", "types": ["serial"],
            "createTime": "2026-12-07T16:55:40Z", "updateTime": "2026-12-07T16:55:40Z",
            "ffprobe_tryingdata": 2, "sid": 2});
        b.insert(url.into(), t.as_object().cloned().map(Arc::new));
    }
    env.ctx.db.save_bucket(&key, b, GoTime::now());

    // 2160p — новая запись, 1080p — прежняя.
    assert_eq!(env.run(1).await, "ok 2 +2 ~1 =0 !0");
    let b = env.bucket("Симпсоны", "The Simpsons");
    let urls: Vec<_> = b.keys().map(String::as_str).collect();
    assert_eq!(
        urls,
        [
            "https://kinozal.tv/details.php?id=10",
            "https://rudub.world/article/10#1080p",
            "https://rudub.world/article/10#2160p",
            "https://rudub.world/details.php?id=110",
        ]
    );
    let t = b[urls[1]].as_ref().unwrap();
    assert_eq!(text(t, "url"), urls[1]);
    // Продолжена запись 1080p, а не 2160p.
    let tries = |i: usize| b[urls[i]].as_ref().unwrap().get("ffprobe_tryingdata");
    assert_eq!((tries(1).is_some(), tries(2)), (true, None));
    assert!(text(t, "magnet").contains("&dn=s38.1080&"));
    assert_eq!(text(t, "createTime"), "2026-12-21T00:00:00Z");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirecting_host_is_a_working_host() {
    let (site, mirror) = Site::start().await;
    fill(&site);
    let (front, host) = Site::start().await;
    *front.redirect.lock().unwrap() = mirror;
    let env = Env::new(&host, "http://127.0.0.1:9/");
    let before = env.yaml();
    assert_eq!(env.run(1).await, "ok 2 +3 ~0 =0 !0");
    assert_eq!(env.yaml(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_host_is_replaced_by_the_mirror() {
    let (site, mirror) = Site::start().await;
    fill(&site);
    let (page, page_url) = Site::start().await;
    page.put(
        "/",
        200,
        fixture("mirror.html").replace("https://ru2.rudub.work/", &format!("{mirror}/")),
    );
    // Сайт жив, но каталога на нём нет.
    let (dead, host) = Site::start().await;
    dead.put("/serials/", 200, "<h1>Домен продаётся</h1>");
    let env = Env::new(&host, &format!("{page_url}/"));
    env.config(|c| c.trackers.rudub.cookie = "a=b".into());
    assert_eq!(env.run(1).await, "ok 2 +3 ~0 =0 !0");
    assert_eq!(
        dead.take_log(),
        ["/serials/ cookie=a=b", "/serials/ cookie=a=b"]
    );
    assert_eq!(page.take_log(), ["/"], "no cookie for rudub.site");
    assert_eq!(
        env.yaml(),
        format!("# мой\nRudub:\n  host: \"{mirror}\" # адрес\n  parseDelay: 0\n")
    );
    assert!(
        env.bucket("Симпсоны", "The Simpsons")
            .contains_key("https://rudub.world/article/10#1080p")
    );
}

/// `init.yaml` не записать — обход всё равно идёт по зеркалу.
#[tokio::test(flavor = "multi_thread")]
async fn an_unwritable_config_does_not_stop_the_crawl() {
    let (site, mirror) = Site::start().await;
    fill(&site);
    let (page, page_url) = Site::start().await;
    page.put(
        "/",
        200,
        format!(r#"<p class="rdb-mirror"><a href="{mirror}">"#),
    );
    let env = Env::new("http://127.0.0.1:9", &format!("{page_url}/"));
    std::fs::remove_file(env.dir.path().join("init.yaml")).unwrap();
    assert_eq!(env.run(1).await, "ok 2 +3 ~0 =0 !0");
    assert!(!env.dir.path().join("init.yaml").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn no_working_mirror_is_an_error() {
    let (page, page_url) = Site::start().await;
    let (dead, host) = Site::start().await;
    let env = Env::new(&host, &format!("{page_url}/"));
    let before = env.yaml();

    let got = env.run(1).await;
    let want = format!("error 0 +0 ~0 =0 !0 rudub: {host}: http 404; {page_url}/: http 404");
    assert_eq!(got, want);
    page.put("/", 200, "<p>скоро</p>");
    assert!(env.run(1).await.ends_with(": no mirror on the page"));
    page.put(
        "/",
        200,
        format!(r#"<p class="rdb-mirror"><a href="{host}/">"#),
    );
    dead.take_log();
    assert!(env.run(1).await.ends_with(" names the same address"));
    assert_eq!(dead.take_log().len(), 2, "not asked a third time");
    page.put(
        "/",
        200,
        format!(r#"<p class="rdb-mirror"><a href="{page_url}/">"#),
    );
    assert!(
        env.run(1)
            .await
            .ends_with(&format!("mirror {page_url}: http 404"))
    );
    assert_eq!(env.yaml(), before);

    env.config(|c| c.trackers.rudub.host = " / ".into());
    assert_eq!(env.run(1).await, "config missing 0 +0 ~0 =0 !0");
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_of_pages_and_downloads() {
    let (site, host) = Site::start().await;
    fill(&site);
    let env = Env::new(&host, "http://127.0.0.1:9/");
    site.put("/article/10", 503, "");
    site.put("/dl/11/1080/", 404, "<html>");
    site.put("/serials/page/2/", 500, "");
    assert_eq!(env.run(3).await, "ok 2 +0 ~0 =0 !3");
    // Неудачные карточки запрашиваются снова.
    fill(&site);
    site.put("/article/11", 200, "<p>заглушка</p>");
    site.put("/dl/10/1080/", 200, "не торрент");
    assert_eq!(env.run(1).await, "ok 2 +1 ~0 =0 !2");
    fill(&site);
    assert_eq!(env.run(1).await, "ok 2 +2 ~0 =1 !0");
}

/// Скачивание закрыто гостям: прогон обрывается на первой раздаче.
#[tokio::test(flavor = "multi_thread")]
async fn closed_downloads_stop_the_crawl() {
    for (code, body, why) in [
        (403, "", "rudub: download http 403"),
        (401, "", "rudub: download http 401"),
        (200, "\n<html>войдите", "a page came instead of a .torrent"),
    ] {
        let (site, host) = Site::start().await;
        fill(&site);
        site.put("/dl/10/2160/", code, body);
        let env = Env::new(&host, "http://127.0.0.1:9/");
        let got = env.run(1).await;
        assert!(got.starts_with("work_login 2 +0 ~0 =0 !0 "), "{got}");
        assert!(
            got.contains(why) && got.ends_with(": not authorized"),
            "{got}"
        );
        assert_eq!(site.take_log().len(), 3);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_crawl_at_a_time_and_pauses() {
    let (site, host) = Site::start().await;
    fill(&site);
    let env = Env::new(&host, "http://127.0.0.1:9/");
    {
        let _busy = RunFlag::try_take(&env.parser.busy).unwrap();
        assert_eq!(env.run(1).await, "work 0 +0 ~0 =0 !0");
    }
    env.config(|c| c.trackers.rudub.parse_delay = 700);
    let log = Arc::new(PauseLog::default());
    env.ctx.record_pauses(log.clone());
    env.run(2).await;
    // Пауза — перед каждым запросом, кроме первого: страницы 2 раздач и
    // анонса, три .torrent, вторая страница каталога.
    assert_eq!(log.take(), vec!["pause 700"; 7]);

    // Мёртвый адрес: пауза перед второй попыткой и перед зеркалом.
    let (page, page_url) = Site::start().await;
    page.put(
        "/",
        200,
        format!(r#"<p class="rdb-mirror"><a href="{host}">"#),
    );
    let env = Env::new("http://127.0.0.1:9", &format!("{page_url}/"));
    env.config(|c| c.trackers.rudub.parse_delay = 700);
    env.ctx.record_pauses(log.clone());
    site.catalogue(1, &[("12", "2026-08-01", "2026 · 1 сезон")]);
    assert_eq!(env.run(1).await, "ok 1 +0 ~0 =1 !0");
    assert_eq!(log.take(), vec!["pause 700"; 3]);
}
