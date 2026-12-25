//! Юнит-тесты kinozal: перенос `kinozal_test.go`, `login_test.go` и
//! `cycle_test.go`, плюс ветки входа через поддельный браузер, которые Go
//! golden намеренно не запускает (иначе поднялся бы настоящий Chrome).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ulov_fetch::flare::{BoxFuture, Cookie, Solution, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;
use ulov_filedb::gotime;

use crate::cycle::{self, NestedTasks, Task};

use super::*;

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/kinozal")
        .join(name);
    std::fs::read(path).unwrap()
}

fn fixture_text(name: &str) -> String {
    String::from_utf8(fixture(name)).unwrap()
}

fn synthetic_section(cat: &str) -> String {
    let all = fixture_text("synthetic_rows.html");
    let start = format!("<!-- cat:{cat} -->");
    let end = format!("<!-- /cat:{cat} -->");
    let body = all.split_once(&start).unwrap().1;
    body.split_once(&end).unwrap().0.to_string()
}

fn fixed_zone(hours: i32) -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(hours * 3600).unwrap())
}

fn str_field<'a>(row: &'a ulov_filedb::Torrent, name: &str) -> &'a str {
    row.get(name)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}

// ------------------------------------------------------------------ разбор

#[test]
fn live_title_shapes_are_preserved() {
    let cases = [
        (
            "8",
            "Профессионалы / The Professionals / 1960 / ЛО СТ / BDRip (AVC)",
            "Профессионалы",
            "The Professionals",
            1960,
        ),
        (
            "8",
            "Братья / Brothers / 2009 / ДБ ПМ / BDRip (AVC)",
            "Братья",
            "Brothers",
            2009,
        ),
        (
            "46",
            "Укрытие (Бункер) (3 сезон: 1-4 серия из 10) / Silo / 2026 / ПМ / WEB-DL (1080p)",
            "Укрытие",
            "Silo",
            2026,
        ),
        (
            "45",
            "Бим (Пёс в законе) (3 сезон: 1-25 серии из 30) / 2023-2024 / РУ / WEB-DL",
            "Бим",
            "",
            2023,
        ),
        (
            "45",
            "Тайга (1 сезон: 1-8 серии из 8) / 2026 / РУ / WEB-DL",
            "Тайга",
            "",
            2026,
        ),
        (
            "49",
            "NG. Самая большая акула-мако / Worlds Biggest Mako / 2026 / ПД / WEB-DL",
            "NG. Самая большая акула-мако",
            "Worlds Biggest Mako",
            2026,
        ),
    ];
    for (cat, title, name, original, year) in cases {
        assert_eq!(
            parse_title(cat, title, title),
            (name.to_string(), original.to_string(), year),
            "cat={cat}, title={title:?}"
        );
    }
}

#[test]
fn every_title_grammar_branch_is_covered() {
    let cases = [
        (
            "8",
            "Русское (вариант) / Original (alt) / 2024 / WEB-DL",
            "Русское",
            "Original",
            2024,
            "",
        ),
        (
            "8",
            "Только русское / 2023 / WEBRip",
            "Только русское",
            "",
            2023,
            "",
        ),
        (
            "45",
            "Тайга (1 сезон: 1-8 серии из 8) / 2026 / WEB-DL",
            "Тайга",
            "",
            2026,
            "сезон",
        ),
        (
            "45",
            "Дело (Серии 1-4 из 4) / 2025 / WEBRip",
            "Дело",
            "",
            2025,
            "",
        ),
        (
            "46",
            "Укрытие (3 сезон: 1-4 серии из 10) / Silo / 2026 / WEB-DL",
            "Укрытие",
            "Silo",
            2026,
            "сезон",
        ),
        (
            "46",
            "Мост (1-6 серии из 6) / The Bridge / 2024 / WEBRip",
            "Мост",
            "The Bridge",
            2024,
            "",
        ),
        (
            "46",
            "Короткий сериал / Short Show / 2022 / WEB-DL",
            "Короткий сериал",
            "Short Show",
            2022,
            "",
        ),
        (
            "49",
            "Передача / Programme / 2021 / HDTV",
            "Передача",
            "Programme",
            2021,
            "",
        ),
        (
            "49",
            "Короткая передача / 2020 / HDTV",
            "Короткая передача",
            "",
            2020,
            "",
        ),
    ];
    for (cat, title, name, original, year, row) in cases {
        assert_eq!(
            parse_title(cat, title, row),
            (name.to_string(), original.to_string(), year),
            "cat={cat}, title={title:?}"
        );
    }
    assert_eq!(
        parse_title("unknown", "Фильм / Film / 2020", ""),
        Default::default()
    );
    assert_eq!(parse_title("45", "не подходит", ""), Default::default());
}

#[test]
fn category_table_and_fallback_name_match_go() {
    for cat in [
        "8", "6", "15", "17", "35", "39", "13", "14", "24", "11", "9", "47", "18", "37", "12",
        "10", "7", "16",
    ] {
        assert_eq!(category_types(cat), vec!["movie".to_string()], "{cat}");
    }
    for cat in ["45", "46"] {
        assert_eq!(category_types(cat), vec!["serial".to_string()], "{cat}");
    }
    for cat in ["49", "50"] {
        assert_eq!(category_types(cat), vec!["tvshow".to_string()], "{cat}");
    }
    for cat in ["21", "22"] {
        assert_eq!(
            category_types(cat),
            vec!["multfilm".to_string(), "multserial".to_string()],
            "{cat}"
        );
    }
    assert_eq!(category_types("20"), vec!["anime".to_string()]);
    assert!(category_types("999").is_empty());

    assert_eq!(fallback_name("Название [сезон] / Original"), "Название");
    assert_eq!(fallback_name("Название/Original"), "Название");
    assert_eq!(fallback_name("Название (2020)"), "Название");
    assert_eq!(fallback_name("Название | хвост"), "Название");
    assert_eq!(fallback_name("  Просто название  "), "Просто название");
}

#[test]
fn fixture_listing_parses_all_eight_rows() {
    let zone = fixed_zone(3);
    let rows = parse_page_html(
        "https://kinozal.guru",
        "46",
        &fixture_text("browse_cat46.html"),
        &zone,
    );
    assert_eq!(rows.len(), 8);
    assert!(
        rows.iter()
            .all(|r| str_field(r, "trackerName") == "kinozal")
    );
    assert!(
        rows.iter()
            .all(|r| str_field(r, "url").starts_with("https://kinozal.guru/details.php?id="))
    );
    assert!(rows.iter().all(|r| !str_field(r, "name").is_empty()));
    assert!(rows.iter().all(|r| !str_field(r, "sizeName").is_empty()));
    assert!(rows.iter().all(|r| !str_field(r, "createTime").is_empty()));
}

#[test]
fn synthetic_rows_cover_entities_nbsp_bad_fields_and_every_family() {
    let zone = jiff::tz::TimeZone::UTC;
    let expected = [
        // В UTC «01.01.0001» — нулевое время Go, и строка пропускается
        // (в зоне эталона +03:00 — нет).
        ("8", 18),
        ("45", 6),
        ("46", 5),
        ("49", 3),
        ("22", 2),
        ("21", 1),
        ("20", 3),
    ];
    for (cat, count) in expected {
        let rows = parse_page_html("http://HOST", cat, &synthetic_section(cat), &zone);
        assert_eq!(rows.len(), count, "cat={cat}");
    }

    let movies = parse_page_html("http://HOST", "8", &synthetic_section("8"), &zone);
    let first = movies
        .iter()
        .find(|r| str_field(r, "url").ends_with("id=8001"))
        .unwrap();
    assert_eq!(str_field(first, "name"), "Фильм & друзья");
    assert_eq!(str_field(first, "originalname"), "Film & Friends");
    assert_eq!(first["relased"].as_i64(), Some(2024));
    assert_eq!(str_field(first, "sizeName"), "512 КБ");

    let nbsp = movies
        .iter()
        .find(|r| str_field(r, "url").ends_with("id=8002"))
        .unwrap();
    assert_eq!(str_field(nbsp, "name"), "Только русское");
    assert_eq!(str_field(nbsp, "sizeName"), "701,5 МБ");

    let fallback = movies
        .iter()
        .find(|r| str_field(r, "url").ends_with("id=8003"))
        .unwrap();
    // `replaceBadNames` runs before splitting the rows; the slash in this
    // one known title must therefore not truncate the fallback name.
    assert_eq!(str_field(fallback, "name"), "ВандаВижн");
    assert!(str_field(fallback, "title").contains("&amp; Еж"));
    assert_eq!(str_field(fallback, "sizeName"), "2.278 ТБ");
}

#[test]
fn atoi_overflow_saturates_inside_a_row() {
    // Переполнение не кладётся в golden-синтетику: Go-дамп читает бакет во
    // float64 и теряет точность. Поведение `strconv.Atoi` проверяется здесь.
    let body = r#"<tr class='first bg'><td><a href="/details.php?id=1" class="r1">Фильм / Film / 2020</a></td><td class='s'>1 ГБ</td><td class='sl_s'>999999999999999999999999</td><td class='sl_p'>888888888888888888888888</td><td class='s'>18.12.2026 в 10:20</td></tr>"#;
    let rows = parse_page_html("http://HOST", "8", body, &jiff::tz::TimeZone::UTC);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sid"].as_i64(), Some(i64::MAX));
    assert_eq!(rows[0]["pir"].as_i64(), Some(i64::MAX));

    assert_eq!(atoi("999999999999999999999999"), i64::MAX);
    // Шаблон года, как и Go-regexp, берёт ровно первые четыре цифры.
    assert_eq!(
        parse_title("8", "Фильм / Film / 999999999999999999999999 / WEB-DL", "").2,
        9999
    );
}

#[test]
fn create_time_accepts_go_months_and_rejects_bad_civil_dates() {
    let zone = fixed_zone(3);
    let at = |s: &str, layout: &str| {
        parse_create_time(s, layout, &zone).map(gotime::format_rfc3339_nano)
    };
    assert_eq!(
        at(" 1 ЯНВ. 2024 ", "02.01.2006").as_deref(),
        Some("2023-12-31T21:00:00Z")
    );
    assert_eq!(
        at("29 февраля 2024", "02.01.2006").as_deref(),
        Some("2024-02-28T21:00:00Z")
    );
    assert_eq!(
        at("31 Dec 2023", "02.01.2006").as_deref(),
        Some("2023-12-30T21:00:00Z")
    );
    assert_eq!(
        at("18.12.2026 09:05", "02.01.2006 15:04").as_deref(),
        Some("2026-12-18T06:05:00Z")
    );
    for bad in [
        "30.02.2026",
        "00.12.2026",
        "18.13.2026",
        "18.12.2026 24:00",
        "18.12.2026 хвост",
        "",
    ] {
        assert!(at(bad, "02.01.2006").is_none(), "{bad:?}");
    }
}

// ----------------------------------------------------- кодировка и признаки

fn cp1251_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{0000}'..='\u{007f}' => out.push(c as u8),
            '\u{0410}'..='\u{044f}' => out.push((c as u32 - '\u{0410}' as u32 + 0xc0) as u8),
            '\u{0401}' => out.push(0xa8),
            '\u{0451}' => out.push(0xb8),
            '\u{2014}' => out.push(0x97),
            _ => out.push(b'?'),
        }
    }
    out
}

#[test]
fn body_charset_is_sniffed_from_the_bytes() {
    let utf8 = "Увы, вы Зритель. Вам доступно к просмотру всего 100 раздач в сутки.";
    assert_eq!(decode_kinozal_body(utf8.as_bytes()), utf8);

    let browse = "Кинозал.GURU — строка";
    assert_eq!(decode_kinozal_body(&cp1251_bytes(browse)), browse);

    // Детали в CP1251 не содержат бренд страницы. Старый sniff ошибался
    // именно на таком теле.
    let details = "Инфо хеш: ABCDEF";
    assert_eq!(decode_kinozal_body(&cp1251_bytes(details)), details);
    assert_eq!(
        decode_kinozal_body(fixture_text("browse_cat46.html").as_bytes()),
        fixture_text("browse_cat46.html")
    );
}

#[test]
fn logged_in_is_proved_from_both_sides() {
    let listing = fixture_text("browse_cat46.html");
    assert_eq!(logged_in(&listing), (true, false));

    let renamed = listing.replace(">Выход</a>", ">Exit</a>");
    assert_eq!(logged_in(&renamed), (true, true));

    let challenge = fixture_text("cf_challenge.html");
    assert_eq!(logged_in(&challenge), (false, false));
    assert_eq!(
        logged_in("<title>Вход :: Кинозал.GURU</title><form></form>"),
        (false, false)
    );
    assert_eq!(
        logged_in("<title>Кинозал.GURU</title><p>без строк</p>"),
        (false, false)
    );
    assert_eq!(
        logged_in("<tr class=bg><td>строка без бренда</td></tr>"),
        (false, false)
    );
}

#[test]
fn cloudflare_challenge_is_not_confused_with_a_listing() {
    assert!(looks_like_cf_challenge(&fixture_text("cf_challenge.html")));
    let listing = fixture_text("browse_cat46.html");
    assert!(!looks_like_cf_challenge(&listing));
    assert!(!looks_like_cf_challenge(&format!(
        "{listing}<script>window._cf_chl_opt={{}}</script>"
    )));
    for body in [
        "<script>window._cf_chl_opt={}</script>",
        r#"<script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1"></script>"#,
        "<title>Just a moment...</title>",
    ] {
        assert!(looks_like_cf_challenge(body), "{body}");
    }
    assert!(!looks_like_cf_challenge(""));
}

#[test]
fn login_form_is_encoded_like_url_values() {
    assert_eq!(
        encode_login_form("user name", "p&ss=1"),
        "password=p%26ss%3D1&returnto=&username=user+name"
    );
    assert_eq!(
        encode_login_form("a+b", ""),
        "password=&returnto=&username=a%2Bb"
    );
}

// --------------------------------------------------------------- FakeFlare

const CF_PAGE: &str = "<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt={}</script></body></html>";

struct FakeFlare {
    post: Mutex<Option<V1Response>>,
    requests: Mutex<Vec<V1Request>>,
    get_fails: bool,
}

impl FakeFlare {
    fn new(post: Option<V1Response>) -> Arc<FakeFlare> {
        Arc::new(FakeFlare {
            post: Mutex::new(post),
            requests: Mutex::new(Vec::new()),
            get_fails: false,
        })
    }

    fn failing() -> Arc<FakeFlare> {
        Arc::new(FakeFlare {
            post: Mutex::new(None),
            requests: Mutex::new(Vec::new()),
            get_fails: true,
        })
    }

    fn posts(&self) -> Vec<V1Request> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.cmd == "request.post")
            .cloned()
            .collect()
    }
}

fn solution(url: &str, cookies: &[(&str, &str)], body: &str) -> V1Response {
    V1Response {
        status: "ok".into(),
        message: String::new(),
        solution: Some(Solution {
            url: url.into(),
            status: 200,
            response: body.into(),
            cookies: cookies
                .iter()
                .map(|(name, value)| Cookie {
                    name: (*name).into(),
                    value: (*value).into(),
                    domain: String::new(),
                    path: "/".into(),
                })
                .collect(),
            user_agent: "Mozilla/5.0 FakeBrowser".into(),
            turnstile_token: String::new(),
        }),
    }
}

impl FlareBackend for FakeFlare {
    fn request(&self, req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        self.requests.lock().unwrap().push(req.clone());
        let response = if req.cmd == "request.post" {
            self.post.lock().unwrap().clone().unwrap_or(V1Response {
                status: "error".into(),
                message: "browser crashed".into(),
                solution: None,
            })
        } else if self.get_fails {
            V1Response {
                status: "error".into(),
                message: "Timeout after 90 seconds".into(),
                solution: None,
            }
        } else {
            solution(
                &req.url,
                &[("cf_clearance", "cf"), ("browser_cookie", "jar")],
                "<html><title>Кинозал.GURU</title></html>",
            )
        };
        Box::pin(async move { response })
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Debug, Clone)]
struct RequestLog {
    method: Method,
    path: String,
    body: String,
    cookie: String,
    user_agent: String,
    origin: String,
    referer: String,
}

#[derive(Default)]
struct Stub {
    login_challenged: bool,
    login_succeeds: bool,
    always_guest: bool,
    accept_any_browse_cookie: bool,
    browse_broken: bool,
    /// Страницы после этой по счёту отвечают 500 (0 — никогда).
    browse_broken_after: usize,
    logins: usize,
    pages: usize,
    requests: Vec<RequestLog>,
}

fn header_text(headers: &HeaderMap, name: header::HeaderName) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn serve(stub: Arc<Mutex<Stub>>) -> String {
    async fn handle(
        State(stub): State<Arc<Mutex<Stub>>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let mut s = stub.lock().unwrap();
        s.requests.push(RequestLog {
            method,
            path: uri.path().to_string(),
            body: String::from_utf8_lossy(&body).into_owned(),
            cookie: header_text(&headers, header::COOKIE),
            user_agent: header_text(&headers, header::USER_AGENT),
            origin: header_text(&headers, header::ORIGIN),
            referer: header_text(&headers, header::REFERER),
        });
        match uri.path() {
            "/takelogin.php" => {
                s.logins += 1;
                if s.login_challenged {
                    return (
                        StatusCode::FORBIDDEN,
                        [("cf-mitigated", "challenge")],
                        CF_PAGE,
                    )
                        .into_response();
                }
                if !s.login_succeeds {
                    return (StatusCode::OK, "<html>credentials refused</html>").into_response();
                }
                let mut response = StatusCode::FOUND.into_response();
                response.headers_mut().append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("uid=12345; Path=/; HttpOnly"),
                );
                response.headers_mut().append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("pass=directPass; Path=/; HttpOnly"),
                );
                response
            }
            "/browse.php" => {
                s.pages += 1;
                if s.browse_broken || (s.browse_broken_after > 0 && s.pages > s.browse_broken_after)
                {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response();
                }
                let cookie = header_text(&headers, header::COOKIE);
                if s.always_guest || (!s.accept_any_browse_cookie && !cookie.contains("uid=12345"))
                {
                    return "<html><head><title>Вход :: Кинозал.GURU</title></head><body><form></form></body></html>"
                        .into_response();
                }
                r#"<html><head><title>Раздачи :: Кинозал.GURU</title></head><body><a>Выход</a><tr class=bg><td>listing row</td></tr></body></html>"#
                    .into_response()
            }
            "/get_srv_details.php" => StatusCode::NOT_FOUND.into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    let app = axum::Router::new().fallback(handle).with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn ctx_with(
    host: &str,
    user: &str,
    password: &str,
    cookie: &str,
    flare: Arc<dyn FlareBackend>,
) -> (tempfile::TempDir, Arc<Ctx>) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.kinozal;
    ts.host = host.into();
    ts.fetch_mode = String::new();
    ts.login.u = user.into();
    ts.login.p = password.into();
    ts.cookie = cookie.into();
    ts.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), flare);
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    ctx.skip_fixed_pauses();
    (dir, ctx)
}

fn offline_parser(user: &str) -> (tempfile::TempDir, Arc<Ctx>, Parser) {
    let (dir, ctx) = ctx_with(
        "https://kinozal.guru",
        user,
        "secret",
        "",
        FakeFlare::new(None),
    );
    let parser = Parser::new(ctx.clone());
    (dir, ctx, parser)
}

// -------------------------------------------------------------------- вход

#[test]
fn login_cookies_require_both_uid_and_pass_and_persist_only_auth() {
    let (_dir, ctx, parser) = offline_parser("someone");
    assert!(!parser.accept_login_cookies(&["uid=12345; Path=/".into()]));
    assert!(!parser.accept_login_cookies(&["pass=abcdef; Path=/".into()]));
    assert!(parser.cookie().is_empty());

    assert!(parser.accept_login_cookies(&[
        "cf_clearance=secret-clearance; Path=/".into(),
        "uid=12345; Path=/".into(),
        "pass=abcdef; Path=/".into(),
    ]));
    assert_eq!(parser.cookie(), "uid=12345; pass=abcdef;");
    let (saved, _) = ctx.fetcher.sessions().load_auth("kinozal.guru");
    assert_eq!(saved, "uid=12345; pass=abcdef;");
    assert!(!saved.contains("cf_clearance"));
}

#[tokio::test]
async fn missing_login_is_named_without_touching_the_network() {
    let (_dir, _ctx, parser) = offline_parser("");
    let err = parser.ensure_login().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert_eq!(
        err.message,
        "kinozal: login is not configured: not authorized"
    );
}

#[tokio::test]
async fn an_empty_password_is_still_submitted_like_go() {
    let stub = Arc::new(Mutex::new(Stub {
        login_succeeds: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_dir, ctx) = ctx_with(&host, "someone", "", "", FakeFlare::new(None));
    let parser = Parser::new(ctx);
    parser.ensure_login().await.unwrap();
    let s = stub.lock().unwrap();
    assert_eq!(s.logins, 1);
    let login = s
        .requests
        .iter()
        .find(|r| r.path == "/takelogin.php")
        .unwrap();
    assert_eq!(login.body, "password=&returnto=&username=someone");
}

async fn challenged_login(
    post: Option<V1Response>,
    configured_cookie: &str,
) -> (
    Parser,
    Arc<FakeFlare>,
    Arc<Mutex<Stub>>,
    tempfile::TempDir,
    Arc<Ctx>,
) {
    let stub = Arc::new(Mutex::new(Stub {
        login_challenged: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let flare = FakeFlare::new(post);
    let (dir, ctx) = ctx_with(&host, "someone", "secret", configured_cookie, flare.clone());
    let parser = Parser::new(ctx.clone());
    (parser, flare, stub, dir, ctx)
}

#[tokio::test]
async fn challenged_post_is_resubmitted_in_the_browser_with_all_cookies() {
    let (parser, flare, stub, _dir, ctx) = challenged_login(
        Some(solution(
            "x",
            &[
                ("cf_clearance", "new-clearance"),
                ("uid", "54321"),
                ("pass", "browserPass"),
            ],
            "<html>logged in</html>",
        )),
        "configured=one",
    )
    .await;

    // С кукой из конфига `ensure_login` не входит (как `requireLogin`),
    // поэтому — сам вход, как `takeLogin` в Go-шных тестах.
    parser.take_login().await.unwrap();
    assert_eq!(parser.cookie(), "uid=54321; pass=browserPass;");
    // Блока Cloudflare нет — только обычная пауза после попытки.
    let (_, reason) = parser.login_cooldown_remaining().unwrap();
    assert_eq!(reason, "recent login attempt");
    assert_eq!(
        ctx.fetcher.sessions().load_auth("127.0.0.1").0,
        parser.cookie()
    );

    let posts = flare.posts();
    assert_eq!(posts.len(), 1);
    assert!(posts[0].url.ends_with("/takelogin.php"));
    assert_eq!(
        posts[0].post_data,
        "password=secret&returnto=&username=someone"
    );
    let browser_cookies: BTreeMap<&str, &str> = posts[0]
        .cookies
        .iter()
        .map(|c| (c.name.as_str(), c.value.as_str()))
        .collect();
    assert_eq!(browser_cookies.get("configured"), Some(&"one"));
    // `cf_clearance` браузер держит свою: `cookiesForBrowser` её вырезает.
    assert_eq!(browser_cookies.get("cf_clearance"), None);
    assert_eq!(browser_cookies.get("browser_cookie"), Some(&"jar"));

    // Челлендж на POST `Fetcher` повторяет один раз (как `Do`), затем — браузер.
    let s = stub.lock().unwrap();
    assert_eq!(s.logins, 2);
    let login = s
        .requests
        .iter()
        .find(|r| r.path == "/takelogin.php")
        .unwrap();
    assert_eq!(login.method, Method::POST);
    assert_eq!(login.body, "password=secret&returnto=&username=someone");
    assert!(login.cookie.contains("configured=one"), "{}", login.cookie);
    assert!(login.cookie.contains("cf_clearance=cf"), "{}", login.cookie);
    assert_eq!(login.user_agent, "Mozilla/5.0 FakeBrowser");
    assert_eq!(login.origin, host_from_request(&login.referer));
}

fn host_from_request(referer: &str) -> String {
    referer.trim_end_matches('/').to_string()
}

#[tokio::test]
async fn browser_failure_arms_the_long_cloudflare_cooldown() {
    let (parser, _flare, stub, _dir, _ctx) = challenged_login(None, "").await;
    let err = parser.ensure_login().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert!(err.message.contains("cloudflare challenge"), "{err}");
    let (remaining, reason) = parser.login_cooldown_remaining().expect("no cooldown");
    assert!(remaining > Duration::from_secs(14 * 60), "{remaining:?}");
    assert!(reason.contains("cloudflare"), "{reason}");

    // Два POST — первый и повтор `Fetcher` после челленджа; во второй раз
    // пауза не пускает к форме вовсе.
    let again = parser.ensure_login().await.unwrap_err();
    assert!(again.message.contains("not retrying login"), "{again}");
    assert_eq!(stub.lock().unwrap().logins, 2);
}

#[tokio::test]
async fn browser_form_without_auth_cookies_is_not_success() {
    let captcha = r#"<html><form><img src="captcha.php"><input name="captcha"></form></html>"#;
    let (parser, _flare, _stub, _dir, _ctx) =
        challenged_login(Some(solution("x", &[("cf_clearance", "cf2")], captcha)), "").await;
    let err = parser.ensure_login().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert!(parser.cookie().is_empty());
    let (remaining, _) = parser.login_cooldown_remaining().expect("no cooldown");
    assert!(remaining > Duration::from_secs(14 * 60), "{remaining:?}");
}

#[tokio::test]
async fn origin_refusal_uses_the_ordinary_two_minute_cooldown_and_no_browser() {
    let stub = Arc::new(Mutex::new(Stub::default()));
    let host = serve(stub.clone()).await;
    let flare = FakeFlare::new(None);
    let (_dir, ctx) = ctx_with(&host, "someone", "wrong", "", flare.clone());
    let parser = Parser::new(ctx);

    let err = parser.ensure_login().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert!(err.message.contains("need uid+pass"), "{err}");
    assert!(flare.posts().is_empty());
    let (remaining, _) = parser.login_cooldown_remaining().expect("no cooldown");
    assert!(remaining <= Duration::from_secs(2 * 60), "{remaining:?}");
    assert!(remaining > Duration::from_secs(60), "{remaining:?}");

    let again = parser.ensure_login().await.unwrap_err();
    assert!(again.message.contains("login on cooldown"), "{again}");
    assert_eq!(stub.lock().unwrap().logins, 1);
    parser.expire_login_cooldown();
    assert!(parser.login_cooldown_remaining().is_none());
}

#[tokio::test]
async fn configured_user_agent_wins_over_the_browser_user_agent() {
    let stub = Arc::new(Mutex::new(Stub {
        login_succeeds: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_dir, ctx) = ctx_with(&host, "someone", "secret", "", FakeFlare::new(None));
    let mut cfg = (*ctx.config()).clone();
    cfg.trackers.kinozal.user_agent = "  custom-ua  ".into();
    ctx.set_config(cfg);
    let parser = Parser::new(ctx);
    parser.ensure_login().await.unwrap();
    let s = stub.lock().unwrap();
    let login = s
        .requests
        .iter()
        .find(|r| r.path == "/takelogin.php")
        .unwrap();
    assert_eq!(login.user_agent, "custom-ua");
}

// ------------------------------------------------------------- authorize

#[tokio::test]
async fn authorize_probes_once_when_the_saved_session_is_alive() {
    let stub = Arc::new(Mutex::new(Stub {
        accept_any_browse_cookie: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_dir, ctx) = ctx_with(
        &host,
        "someone",
        "secret",
        "uid=config; pass=config;",
        FakeFlare::new(None),
    );
    let parser = Parser::new(ctx);
    parser.authorize().await.unwrap();
    let s = stub.lock().unwrap();
    assert_eq!((s.pages, s.logins), (1, 0));
}

#[tokio::test]
async fn authorize_spends_exactly_one_login_on_a_dead_session() {
    let stub = Arc::new(Mutex::new(Stub {
        login_succeeds: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_dir, ctx) = ctx_with(&host, "someone", "secret", "", FakeFlare::new(None));
    let parser = Parser::new(ctx);
    assert!(parser.accept_login_cookies(&["uid=999; Path=/".into(), "pass=dead; Path=/".into(),]));

    parser.authorize().await.unwrap();
    assert_eq!(parser.cookie(), "uid=12345; pass=directPass;");
    let s = stub.lock().unwrap();
    assert_eq!((s.pages, s.logins), (2, 1));
}

#[tokio::test]
async fn authorize_refuses_when_a_fresh_login_is_still_a_guest() {
    let stub = Arc::new(Mutex::new(Stub {
        login_succeeds: true,
        always_guest: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_dir, ctx) = ctx_with(&host, "someone", "secret", "", FakeFlare::new(None));
    let parser = Parser::new(ctx);
    assert!(parser.accept_login_cookies(&["uid=999; Path=/".into(), "pass=dead; Path=/".into(),]));

    let err = parser.authorize().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert!(err.message.contains("even after a fresh login"), "{err}");
    let s = stub.lock().unwrap();
    assert_eq!((s.pages, s.logins), (2, 1));
}

#[tokio::test]
async fn disabled_parse_never_attempts_login() {
    let (_dir, ctx) = ctx_with("http://127.0.0.1:1", "", "", "", FakeFlare::failing());
    let mut cfg = (*ctx.config()).clone();
    cfg.disable_trackers = vec!["KiNoZaL".into()];
    ctx.set_config(cfg);
    let parser = Parser::new(ctx);
    let result = parser.parse(0).await.unwrap();
    assert_eq!(result.status, "disabled");
    assert!(result.by_category.is_none());
}

// ----------------------------------------------------------- суточный лимит

#[test]
fn view_limit_is_rank_independent_and_the_window_expires() {
    for body in [
        "Увы, вы Зритель. Вам доступно к просмотру всего 100 раздач в сутки.",
        "Увы, вы Опытный Зритель. Вам доступно к просмотру всего 150 раздач в сутки",
    ] {
        assert!(is_view_limit(body), "{body}");
    }
    for body in [
        "Инфо хеш: 0123456789abcdef0123456789abcdef01234567",
        "Раздача удалена",
        "",
    ] {
        assert!(!is_view_limit(body), "{body:?}");
    }

    let (_dir, _ctx, parser) = offline_parser("someone");
    assert!(!parser.view_limit_in_force());
    assert!(
        parser.note_view_limit(),
        "the first sighting must be logged"
    );
    assert!(
        !parser.note_view_limit(),
        "the explanation must be logged once"
    );
    assert!(parser.view_limit_in_force());
    parser.expire_view_limit();
    assert!(!parser.view_limit_in_force());
    assert!(parser.note_view_limit());
}

// ------------------------------------------------------ вложенный цикл задач

fn cycle_tasks() -> NestedTasks {
    let sweep = vec![Task::new(0), Task::new(1), Task::new(2)];
    let latest = (0..100).map(Task::new).collect();
    BTreeMap::from([(
        "1".into(),
        BTreeMap::from([("&d=2026&t=1".into(), sweep), (String::new(), latest)]),
    )])
}

#[test]
fn the_cycle_counts_only_pages_the_full_sweep_visits() {
    assert!(swept_by_parse_all_task("&d=2026&t=1"));
    assert!(!swept_by_parse_all_task(""));

    let dir = tempfile::tempdir().unwrap();
    let path = cycle::cycle_path(dir.path(), "kinozal");
    let mut tasks = cycle_tasks();
    let (slots, keys) = cycle::slots_from_nested_map(&mut tasks, swept_by_parse_all_task);
    assert_eq!(slots.len(), 3);
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|k| k.contains("&d=2026&t=1")));
    drop(slots);

    let (state, pending) =
        cycle::begin_cycle_nested_with(&path, &mut tasks, true, swept_by_parse_all_task, |_| false);
    assert_eq!(pending, 3);
    assert_eq!(state.map_count, 3);

    for task in tasks
        .get_mut("1")
        .unwrap()
        .get_mut("&d=2026&t=1")
        .unwrap()
        .iter_mut()
    {
        assert!(cycle::note_attempt("kinozal", task, Some(&state), true));
    }
    assert_eq!(
        cycle::count_pending_nested(&mut tasks, &state, swept_by_parse_all_task),
        0
    );
    assert!(tasks["1"][""].iter().all(|t| t.cycle_id.is_empty()));

    let (next, next_pending) =
        cycle::begin_cycle_nested_with(&path, &mut tasks, true, swept_by_parse_all_task, |_| false);
    assert_ne!(next.cycle_id, state.cycle_id);
    assert_eq!(next_pending, 3);
}

#[test]
fn nested_tasks_keep_the_go_json_shape() {
    let dir = tempfile::tempdir().unwrap();
    let path = cycle::tasks_path(dir.path(), "kinozal");
    let tasks = cycle_tasks();
    cycle::save_nested_tasks(&path, &tasks).unwrap();
    let loaded = cycle::load_nested_tasks(&path).unwrap();
    assert_eq!(loaded, tasks);
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(json["1"]["&d=2026&t=1"].is_array());
    assert_eq!(json["1"]["&d=2026&t=1"][0]["page"], 0);
    assert_eq!(json["1"][""][99]["page"], 99);
}

#[test]
fn task_dates_without_an_offset_are_utc_like_go() {
    let loc = TimeZone::get("Asia/Jerusalem").unwrap();
    let task = |s: &str| Task {
        update_time: s.to_string(),
        ..Task::new(0)
    };
    // Полчаса после местной полуночи: по UTC это ещё вчерашний вечер.
    let today = jiff::Timestamp::now().to_zoned_datetime(loc.clone()).date();
    let local = today
        .at(0, 30, 0, 0)
        .to_zoned_datetime(loc.clone())
        .unwrap();
    let utc = local.timestamp().to_zoned_datetime(TimeZone::UTC);
    assert_ne!(utc.date(), today);
    let utc_wall = utc.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    assert!(updated_today(&task(&utc_wall), &loc), "{utc_wall}");
    // Та же строка в зоне трекера — вчера (так читает torrentby).
    assert!(!task(&utc_wall).updated_today_in(&loc));
    assert!(updated_today(&task(&utc_wall.replace('T', " ")), &loc));
    assert!(updated_today(
        &task(&local.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()),
        &loc
    ));
    assert!(updated_today(&task(&today.to_string()), &loc));
    assert!(!updated_today(
        &task(&today.yesterday().unwrap().to_string()),
        &loc
    ));
    assert!(!updated_today(&task(&format!(" {utc_wall}")), &loc));
    assert!(!updated_today(&task(" "), &loc));
    assert!(!updated_today(&task("0001-01-01T00:00:00"), &loc));
}

#[tokio::test]
async fn a_login_that_cannot_connect_is_not_an_authorization_failure() {
    // Порт 1 закрыт: `fmt.Errorf("kinozal: login HTTP error: %w", err)`
    // оборачивает ошибку запроса, а не `ErrNotAuthorized`, и `parsealltask`
    // на такой странице тратит бюджет, а не останавливается.
    let (_dir, ctx) = ctx_with(
        "http://127.0.0.1:1",
        "someone",
        "pw",
        "",
        FakeFlare::new(None),
    );
    let parser = Parser::new(ctx);
    let err = parser.take_login().await.unwrap_err();
    assert!(!err.not_authorized, "{err}");
    assert!(
        err.message.starts_with("kinozal: login HTTP error: "),
        "{err}"
    );
}

#[tokio::test]
async fn parselatest_takes_a_hundred_pages_by_default() {
    let stub = Arc::new(Mutex::new(Stub {
        accept_any_browse_cookie: true,
        browse_broken_after: 1,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_dir, ctx) = ctx_with(&host, "", "", "uid=1; pass=2;", FakeFlare::new(None));
    let parser = Parser::new(ctx);
    // Проба сессии, затем 25 разделов по 100 страниц, все с ошибкой.
    assert_eq!(parser.parse_latest(0).await.unwrap(), "ok");
    assert_eq!(stub.lock().unwrap().pages, 1 + 25 * 100);
    stub.lock().unwrap().pages = 0;
    // Больше 100 — тоже 100.
    assert_eq!(parser.parse_latest(1000).await.unwrap(), "ok");
    assert_eq!(stub.lock().unwrap().pages, 1 + 25 * 100);
}

#[tokio::test]
async fn the_login_post_is_sent_in_standard_mode_even_when_the_tracker_uses_the_browser() {
    // `tracker.FetchMode = "standard"`: без этого POST в режиме браузера не
    // повторяется после челленджа, а сразу уходит в `loginViaBrowser`.
    let stub = Arc::new(Mutex::new(Stub {
        login_challenged: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let flare = FakeFlare::new(None);
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.kinozal;
    ts.host = host;
    ts.fetch_mode = "flaresolverr".into();
    ts.login.u = "someone".into();
    ts.login.p = "secret".into();
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), flare);
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    ctx.skip_fixed_pauses();
    let parser = Parser::new(ctx);
    let err = parser.take_login().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert_eq!(stub.lock().unwrap().logins, 2);
}
