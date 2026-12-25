//! Тесты rutracker: перенос `login_test.go`, `loginbackoff_test.go` и
//! `rutracker_test.go` и то, чего эталон не различает: вход через поддельный
//! браузер (там вход запустил бы настоящий Chrome), лестница пауз, разбор
//! дат, отсрочка браузера в цикле, прогон, потерявший большинство разделов.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ulov_fetch::flare::{BoxFuture, Cookie, Solution, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;

fn fixture(name: &str) -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rutracker")
        .join(name);
    std::fs::read(p).unwrap()
}

const CAPTCHA_LOGIN_FORM: &str = r#"<form action="login.php" method="post">
<input type="text" name="login_username" value="">
<input type="password" name="login_password" value="">
<input type="hidden" name="cap_sid" value="9753a5746b94b964b6d70c2fdadaf3df">
<img src="/captcha/pic.php"><input type="text" name="cap_code_9753a5746b94b964b6d70c2fdadaf3df" value="">
<input type="submit" name="login" value="Вход"></form>"#;

const PLAIN_LOGIN_FORM: &str = r#"<form action="login.php" method="post">
<input type="text" name="login_username" value="">
<input type="password" name="login_password" value="">
<input type="submit" name="login" value="Вход"></form>"#;

const CF_PAGE: &str = "<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt={}</script></body></html>";

/// Браузер: `request.get` решает челлендж (кука `cf_clearance`), ответ на
/// `request.post` задаёт тест.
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
                .map(|(n, v)| Cookie {
                    name: (*n).into(),
                    value: (*v).into(),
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
        let resp = if req.cmd == "request.post" {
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
                &[("cf_clearance", "cf"), ("bb_guid", "g")],
                "<html>rutracker</html>",
            )
        };
        Box::pin(async move { resp })
    }
    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Текст в CP1251, как его отдаёт rutracker (обратная [`decode_cp1251`]).
fn cp1251(s: &str) -> Vec<u8> {
    let table: std::collections::HashMap<char, u8> = (0x80u8..=0xff)
        .filter_map(|b| {
            let c = ulov_fetch::decode_cp1251(&[b]).chars().next()?;
            (c != '\u{FFFD}').then_some((c, b))
        })
        .collect();
    s.chars()
        .map(|c| {
            u8::try_from(u32::from(c))
                .ok()
                .filter(u8::is_ascii)
                .or_else(|| table.get(&c).copied())
                .unwrap_or(b'?')
        })
        .collect()
}

/// Что делает поддельный трекер.
#[derive(Default)]
struct Stub {
    /// Вход: Cloudflare отвечает 403 с `cf-mitigated: challenge`.
    login_challenged: bool,
    /// Раздел: челлендж Cloudflare (браузер нужен и странице).
    forum_challenged: bool,
    /// Раздел: 500.
    forum_broken: bool,
    /// Эти разделы: 500.
    broken: std::collections::HashSet<String>,
    /// Этот раздел всегда отдаёт форму входа.
    wall: String,
    /// Тело страницы раздела (по номеру и `start`, `0` — корень); прочие —
    /// пустой список.
    bodies: std::collections::HashMap<(String, String), String>,
    logins: usize,
    pages: usize,
}

async fn serve(stub: Arc<Mutex<Stub>>) -> String {
    async fn handle(
        State(stub): State<Arc<Mutex<Stub>>>,
        uri: Uri,
        _headers: HeaderMap,
        _body: Bytes,
    ) -> Response {
        let mut s = stub.lock().unwrap();
        match uri.path() {
            "/forum/login.php" => {
                s.logins += 1;
                if s.login_challenged {
                    return (
                        StatusCode::FORBIDDEN,
                        [("cf-mitigated", "challenge")],
                        CF_PAGE,
                    )
                        .into_response();
                }
                (
                    StatusCode::FOUND,
                    [(header::SET_COOKIE, "bb_session=ok; path=/")],
                )
                    .into_response()
            }
            "/forum/viewforum.php" => {
                s.pages += 1;
                if s.forum_challenged {
                    return (StatusCode::FORBIDDEN, CF_PAGE).into_response();
                }
                let cat = uri
                    .query()
                    .unwrap_or("")
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("f="))
                    .unwrap_or("")
                    .to_string();
                if s.forum_broken || s.broken.contains(&cat) {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response();
                }
                if cat == s.wall {
                    return PLAIN_LOGIN_FORM.into_response();
                }
                let start = uri
                    .query()
                    .unwrap_or("")
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("start="))
                    .unwrap_or("0")
                    .to_string();
                if let Some(body) = s.bodies.get(&(cat, start)) {
                    return cp1251(body).into_response();
                }
                "<html>rutracker: пустой раздел</html>".into_response()
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
    let app = axum::Router::new().fallback(handle).with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn ctx_with(host: &str, user: &str, flare: Arc<dyn FlareBackend>) -> (tempfile::TempDir, Arc<Ctx>) {
    ctx_in(tempfile::tempdir().unwrap(), host, user, flare)
}

fn ctx_in(
    dir: tempfile::TempDir,
    host: &str,
    user: &str,
    flare: Arc<dyn FlareBackend>,
) -> (tempfile::TempDir, Arc<Ctx>) {
    let mut cfg = ulov_config::Config::defaults();
    let t = &mut cfg.trackers.rutracker;
    t.host = host.into();
    t.fetch_mode = String::new();
    t.login.u = user.into();
    t.login.p = "secret".into();
    t.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), flare);
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    ctx.skip_fixed_pauses();
    (dir, ctx)
}

fn offline_parser(user: &str) -> (tempfile::TempDir, Parser) {
    let (dir, ctx) = ctx_with("https://rutracker.org", user, FakeFlare::new(None));
    (dir, Parser::new(ctx))
}

// ---------------------------------------------------------------- login_test.go

#[test]
fn topic_magnet_is_unescaped() {
    // Ссылка, как её пишет rutracker с 2026-12-19: адрес трекера через «&amp;tr=».
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let tr = "http%3A%2F%2Fbt2.t-ru.org%2Fann%3Fmagnet";
    let page = format!(
        r#"<a href="magnet:?xt=urn:btih:{hash}&amp;tr={tr}" class="med magnet-link" data-topic_id="1">"#
    );
    assert_eq!(
        topic_magnet(&page),
        format!("magnet:?xt=urn:btih:{hash}&tr={tr}")
    );
    // Голый infohash и другой класс ссылки — как раньше.
    let bare = format!(r#"<a href="magnet:?xt=urn:btih:{hash}" class="magnet-link">"#);
    assert_eq!(topic_magnet(&bare), format!("magnet:?xt=urn:btih:{hash}"));
    assert_eq!(topic_magnet("<p>нет ссылки</p>"), "");
}

#[test]
fn captcha_is_recognised_on_the_login_form() {
    assert!(LOGIN_CAPTCHA.is_match(CAPTCHA_LOGIN_FORM));
    assert!(!LOGIN_CAPTCHA.is_match(PLAIN_LOGIN_FORM));
    assert!(
        !LOGIN_CAPTCHA
            .is_match(r#"<table class="torTopic"><a href="viewtopic.php?t=1">x</a></table>"#)
    );
    for only in [
        r#"<input name="cap_sid" value="x">"#,
        r#"<input name="cap_code_deadbeefdeadbeefdeadbeefdeadbeef" value="">"#,
        r#"<input NAME='CAP_SID'>"#,
    ] {
        assert!(LOGIN_CAPTCHA.is_match(only), "{only}");
    }
}

#[test]
fn failed_login_is_not_retried_immediately() {
    let (_d, p) = offline_parser("someone");
    assert!(p.login_blocked().is_none(), "a fresh parser starts blocked");
    p.note_login_failure(LOGIN_COOLDOWN, "credentials rejected");
    let (remaining, reason) = p.login_blocked().expect("no cooldown");
    assert_eq!(reason, "credentials rejected");
    assert!(remaining > Duration::ZERO && remaining <= LOGIN_COOLDOWN);
}

#[test]
fn captcha_cooldown_is_longer_than_a_plain_failure() {
    assert!(LOGIN_CAPTCHA_COOLDOWN > LOGIN_COOLDOWN);
    let (_d, p) = offline_parser("someone");
    p.note_login_failure(LOGIN_CAPTCHA_COOLDOWN, "login form is showing a CAPTCHA");
    let (remaining, reason) = p.login_blocked().unwrap();
    assert!(remaining > LOGIN_COOLDOWN);
    assert!(reason.contains("CAPTCHA"));
}

#[test]
fn cooldown_expires() {
    let (_d, p) = offline_parser("someone");
    p.note_login_failure(Duration::ZERO, "old failure");
    assert!(p.login_blocked().is_none());
}

#[test]
fn successful_login_clears_the_block() {
    let (_d, p) = offline_parser("someone");
    p.note_login_failure(LOGIN_CAPTCHA_COOLDOWN, "login form is showing a CAPTCHA");
    assert!(p.accept_login_cookies("bb_session=x", ""));
    assert!(p.login_blocked().is_none());
    assert_eq!(p.cookie(), "bb_session=x");
}

#[tokio::test]
async fn ensure_login_respects_the_cooldown() {
    let (_d, p) = offline_parser("someone");
    p.note_login_failure(LOGIN_COOLDOWN, "credentials rejected");
    let err = p.ensure_login().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert!(err.message.contains("credentials rejected"), "{err}");
    assert!(
        err.message
            .starts_with("rutracker: not retrying login for 15m0s — "),
        "{err}"
    );
}

#[tokio::test]
async fn unconfigured_login_is_named() {
    let (_d, p) = offline_parser("");
    let err = p.ensure_login().await.unwrap_err();
    assert!(err.not_authorized);
    assert_eq!(
        err.message,
        "rutracker: login is not configured: not authorized"
    );
}

#[test]
fn cf_login_backoff_escalates_and_resets() {
    let (_d, p) = offline_parser("someone");
    let got: Vec<Duration> = (0..6).map(|_| p.note_cf_login_failure()).collect();
    let min = |m: u64| Duration::from_secs(60 * m);
    assert_eq!(
        got,
        [
            Duration::from_secs(30),
            min(2),
            min(5),
            LOGIN_COOLDOWN,
            LOGIN_COOLDOWN,
            LOGIN_COOLDOWN
        ]
    );
    let (_, reason) = p.login_blocked().expect("no block after a failure");
    assert!(!reason.is_empty());
    assert!(p.accept_login_cookies("bb_session=abc", ""));
    assert!(p.login_blocked().is_none());
    assert_eq!(p.note_cf_login_failure(), CF_LOGIN_BACKOFF[0]);
}

#[test]
fn other_login_failures_keep_their_own_windows() {
    let (_d, p) = offline_parser("someone");
    p.note_login_failure(LOGIN_CAPTCHA_COOLDOWN, "login form is showing a CAPTCHA");
    let (d, reason) = p.login_blocked().unwrap();
    assert!(d > LOGIN_COOLDOWN);
    assert!(!reason.is_empty());
}

#[test]
fn a_cookie_without_bb_session_is_not_a_login() {
    let (_d, p) = offline_parser("someone");
    assert!(!p.accept_login_cookies("bb_guid=x; bb_data=y", "cf_clearance=c"));
    assert!(p.cookie().is_empty());
    assert!(p.accept_login_cookies("bb_session=s; bb_data=y", "cf_clearance=c"));
    // Куки Cloudflare остаются при сессии: без них страницы не пройдут.
    assert_eq!(p.cookie(), "cf_clearance=c; bb_session=s; bb_data=y");
}

#[test]
fn login_form_is_encoded_like_url_values() {
    assert_eq!(
        encode_login_form("user name", "p&ss=1"),
        "login=%C2%F5%EE%E4&login_password=p%26ss%3D1&login_username=user+name"
    );
}

// ----------------------------------------------------------- rutracker_test.go

#[test]
fn cf_challenge_is_not_mistaken_for_an_empty_listing() {
    let body = decode_body(&fixture("cf_challenge.html"));
    assert!(looks_like_cf_challenge(&body));
    assert!(!looks_like_login_form(&body));
    assert_eq!(body.split(r#"class="torTopic""#).count(), 1);
}

#[test]
fn cleared_page_is_not_mistaken_for_a_challenge() {
    let body = decode_body(&fixture("cleared_listing.html"));
    assert!(!looks_like_cf_challenge(&body));
    assert_eq!(body.matches(r#"class="torTopic""#).count(), 50);
    assert!(body.contains("/cdn-cgi/challenge-platform/"));
}

#[test]
fn looks_like_cf_challenge_table() {
    for (name, body, want) in [
        (
            "challenge script config",
            "<html><script>window._cf_chl_opt={cType:'managed'}</script></html>",
            true,
        ),
        (
            "challenge platform script",
            r#"<script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1"></script>"#,
            true,
        ),
        (
            "interstitial title",
            "<html><head><title>Just a moment...</title></head></html>",
            true,
        ),
        (
            "real listing",
            r#"<table><tr><td class="torTopic">…</td></tr></table>"#,
            false,
        ),
        (
            "login form",
            r#"<form action="/forum/login.php"><input name="login_username"></form>"#,
            false,
        ),
        ("empty body", "", false),
        (
            "jsd beacon on a cleared page",
            "<script>a.src='/cdn-cgi/challenge-platform/scripts/jsd/main.js'</script>",
            false,
        ),
        (
            "topic mentioning cloudflare",
            r#"<a id="tt-1" href="x">Just a moment (2019)</a><td class="torTopic">x</td>"#,
            false,
        ),
    ] {
        assert_eq!(looks_like_cf_challenge(body), want, "{name}");
    }
}

#[test]
fn decode_body_handles_both_charsets() {
    let cp1251 = [0xf2, 0xee, 0xf0, 0xf0, 0xe5, 0xed, 0xf2];
    assert_eq!(decode_body(&cp1251), "торрент");
    assert_eq!(decode_body("торрент".as_bytes()), "торрент");
}

#[test]
fn a_utf8_page_naming_rutracker_is_read_as_cp1251_like_go() {
    // Латинская метка совпадает в обеих кодировках: тело из браузера тоже
    // читается как CP1251. Так в Go; кириллица при этом портится.
    let body = "rutracker: Фильм".as_bytes();
    let text = decode_body(body);
    assert!(text.starts_with("rutracker: "));
    assert_ne!(text, "rutracker: Фильм");
    assert_eq!(text, decode_cp1251(body));
}

#[test]
fn login_form_is_told_apart_from_a_listing() {
    assert!(looks_like_login_form(PLAIN_LOGIN_FORM));
    assert!(!looks_like_login_form(&format!(
        r#"{PLAIN_LOGIN_FORM}<div class="torTopic">"#
    )));
    assert!(!looks_like_login_form("<html>rutracker</html>"));
}

#[test]
fn category_table_is_well_formed() {
    let mut seen = std::collections::HashSet::new();
    for c in &CATEGORIES {
        assert!(!c.id.is_empty());
        assert!(seen.insert(c.id), "category {} appears twice", c.id);
        assert!(!c.types.is_empty(), "category {} has no types", c.id);
        for t in c.types {
            assert!(
                [
                    "movie",
                    "serial",
                    "multfilm",
                    "multserial",
                    "anime",
                    "documovie",
                    "docuserial",
                    "tvshow",
                    "sport"
                ]
                .contains(t),
                "category {} carries unknown type {t}",
                c.id
            );
        }
        assert_eq!(category(c.id).map(|x| x.id), Some(c.id));
    }
}

#[test]
fn category_coverage_does_not_shrink() {
    // 246 разделов Go без четырёх опустевших архивов и с 507 (отличия от Go).
    assert_eq!(CATEGORIES.len(), 243);
    assert_eq!(quick_categories().count(), 99);
    for id in ["2000", "1999", "1609", "261"] {
        assert!(category(id).is_none(), "emptied archive {id} is crawled");
    }
    let tbbt = category("507").unwrap();
    assert_eq!(
        (tbbt.types, tbbt.kind, tbbt.quick),
        (&["serial"][..], Kind::Serial, true)
    );
    for id in ["7", "33", "84", "498", "1202", "1463", "507"] {
        assert!(!category_types(id).is_empty(), "forum {id} is not covered");
    }
    // Порядок таблицы — порядок parse.
    let first: Vec<&str> = quick_categories().take(3).collect();
    assert_eq!(first, ["549", "22", "1666"]);
    assert_eq!(category_types("46"), ["docuserial", "documovie"]);
    assert!(category_types("1").is_empty());
}

// ------------------------------------------------------------------- разбор

#[test]
fn titles_follow_the_category_grammar() {
    assert_eq!(
        parse_title(
            "549",
            "Аватар в 3Д / Avatar in 3D (Кэмерон) [2009, США, BDRip]"
        ),
        ("Аватар".into(), "Avatar".into(), 2009)
    );
    assert_eq!(
        parse_title(
            "921",
            "Шерлок / Sherlock / Сезон: 4 / Серии: 1-3 из 3 (М) [2017-2018, UK]"
        ),
        ("Шерлок".into(), "Sherlock".into(), 2017)
    );
    // Сериал без «Сезон»/«Серии» и раздел вне таблицы — ничего.
    assert_eq!(
        parse_title("921", "Фильм (Р) [2001, Россия]"),
        Default::default()
    );
    assert_eq!(
        parse_title("1", "Фильм (Р) [2001, Россия]"),
        Default::default()
    );
    assert_eq!(
        parse_title("1105", "Наруто [2002, аниме, TV]"),
        ("Наруто".into(), String::new(), 2002)
    );
    assert_eq!(first_token_title("Хоббит в 3Д [2012]"), "Хоббит");
}

#[test]
fn year_overflow_saturates_like_atoi() {
    // strconv.Atoi при переполнении даёт MaxInt64 вместе с ошибкой, и Go её
    // не смотрит. В синтетику такое не кладётся: дамп эталона теряет точность.
    let (_, _, year) = parse_title("549", "Фильм (Р) [99999999999999999999, США]");
    assert_eq!(year, i64::MAX);
    assert_eq!(atoi(""), 0);
    assert_eq!(atoi("0042"), 42);
}

#[test]
fn list_dates_are_checked_like_time_parse() {
    let z = TimeZone::fixed(jiff::tz::offset(3));
    let t = parse_list_time("2024-02-29 23:59", &z).unwrap();
    assert_eq!(gotime::format_rfc3339_nano(t), "2024-02-29T20:59:00Z");
    for bad in [
        "2026-02-29 10:00",
        "2026-13-01 00:00",
        "2026-12-00 00:00",
        "2026-12-18 24:00",
        "2026-12-18 10:60",
        "2026-12-18 10:00 ",
        "",
    ] {
        assert!(parse_list_time(bad, &z).is_none(), "{bad:?}");
    }
}

#[test]
fn topic_dates_follow_the_go_layout() {
    let z = TimeZone::fixed(jiff::tz::offset(3));
    let at = |v: &str| {
        parse_topic_create_time(v, &z).map(|(t, off)| gotime::format_rfc3339_nano_at(t, off))
    };
    assert_eq!(
        at("18.12.26 21:47").as_deref(),
        Some("2026-12-18T21:47:00+03:00")
    );
    assert_eq!(
        at(" 18.12.26 9:05 ").as_deref(),
        Some("2026-12-18T09:05:00+03:00")
    );
    assert_eq!(
        at("18.12.26   9:05").as_deref(),
        Some("2026-12-18T09:05:00+03:00")
    );
    // Двузначный год: 69 и больше — XX век.
    assert_eq!(
        at("01.01.68 00:00").as_deref(),
        Some("2068-01-01T00:00:00+03:00")
    );
    assert_eq!(
        at("31.12.69 23:59").as_deref(),
        Some("1969-12-31T23:59:00+03:00")
    );
    // `atoi` пакета time принимает знак.
    assert_eq!(
        at("01.01.+5 00:00").as_deref(),
        Some("2005-01-01T00:00:00+03:00")
    );
    assert_eq!(
        at("29.02.24 10:00").as_deref(),
        Some("2024-02-29T10:00:00+03:00")
    );
    for bad in [
        "18-Дек-26 21:47",
        "18-12-26 21:47",
        "1.12.26 10:00",
        "18.1.26 10:00",
        "29.02.26 10:00",
        "18.12.26 24:00",
        "18.12.26 10:60",
        "18.12.26 10:5",
        "18.12.26 10:00x",
        "18.12.2610:00",
        "",
    ] {
        assert!(at(bad).is_none(), "{bad:?}");
    }
}

#[test]
fn task_dates_are_compared_in_the_task_zone() {
    let jerusalem = task_zone(&TimeZone::UTC);
    let mut today = Task::new(0);
    today.mark_today_in(&jerusalem);
    assert!(task_updated_today(&today, &jerusalem));
    let date = jiff::Timestamp::now()
        .to_zoned_datetime(jerusalem.clone())
        .date();
    for (v, want) in [
        (format!("{date}"), true),
        (format!("{date}T12:00:00"), true),
        (format!("{date} 12:00:00.5"), true),
        (format!(" {date}"), false),
        ("0001-01-01T00:00:00".into(), false),
        ("0001-01-01T00:00:00Z".into(), false),
        ("   ".into(), false),
        ("garbage".into(), false),
    ] {
        let t = Task {
            update_time: v.clone(),
            ..Task::new(0)
        };
        assert_eq!(task_updated_today(&t, &jerusalem), want, "{v:?}");
    }
}

// ------------------------------------------------- вход через браузер

async fn challenged_login(post: Option<V1Response>) -> (Parser, Arc<FakeFlare>, tempfile::TempDir) {
    let stub = Arc::new(Mutex::new(Stub {
        login_challenged: true,
        ..Stub::default()
    }));
    let host = serve(stub).await;
    let flare = FakeFlare::new(post);
    let (dir, ctx) = ctx_with(&host, "someone", flare.clone());
    (Parser::new(ctx), flare, dir)
}

#[tokio::test]
async fn a_challenged_post_is_resubmitted_by_the_browser() {
    let (p, flare, _d) = challenged_login(Some(solution(
        "x",
        &[("bb_session", "fromBrowser"), ("cf_clearance", "cf2")],
        "<html>rutracker</html>",
    )))
    .await;
    p.ensure_login().await.unwrap();
    let posts = flare.posts();
    assert_eq!(posts.len(), 1);
    assert!(posts[0].url.ends_with("/forum/login.php"));
    assert_eq!(
        posts[0].post_data,
        "login=%C2%F5%EE%E4&login_password=secret&login_username=someone"
    );
    // Куки браузера (cf_clearance) поверх куки POST; сессия — из браузера.
    assert!(
        p.cookie().contains("bb_session=fromBrowser"),
        "{}",
        p.cookie()
    );
    assert!(p.login_blocked().is_none());
}

#[tokio::test]
async fn a_form_refused_by_rutracker_is_not_called_a_challenge() {
    let (p, _flare, _d) = challenged_login(Some(solution(
        "x",
        &[("bb_guid", "g")],
        &format!("<html>rutracker {PLAIN_LOGIN_FORM}</html>"),
    )))
    .await;
    let err = p.ensure_login().await.unwrap_err();
    assert_eq!(
        err.message,
        "rutracker: login failed — rutracker refused the login form: not authorized"
    );
    let (d, _) = p.login_blocked().unwrap();
    assert!(d > CF_LOGIN_BACKOFF[2], "{d:?}");
    // Лестница Cloudflare не тронута.
    assert_eq!(p.note_cf_login_failure(), CF_LOGIN_BACKOFF[0]);
}

#[tokio::test]
async fn a_browser_form_challenged_too_climbs_the_cf_ladder() {
    let (p, _flare, _d) = challenged_login(Some(solution("x", &[], CF_PAGE))).await;
    let err = p.ensure_login().await.unwrap_err();
    assert_eq!(
        err.message,
        "rutracker: login failed — cloudflare challenge on the login form: not authorized"
    );
    let (d, _) = p.login_blocked().unwrap();
    assert!(d <= CF_LOGIN_BACKOFF[0], "{d:?}");
    assert_eq!(p.note_cf_login_failure(), CF_LOGIN_BACKOFF[1]);
}

#[tokio::test]
async fn a_browser_error_climbs_the_cf_ladder() {
    let (p, _flare, _d) = challenged_login(None).await;
    let err = p.ensure_login().await.unwrap_err();
    assert!(
        err.message
            .contains("cloudflare challenge on the login form"),
        "{err}"
    );
}

#[tokio::test]
async fn a_captcha_in_the_browser_blocks_for_two_hours() {
    let (p, _flare, _d) = challenged_login(Some(solution("x", &[], CAPTCHA_LOGIN_FORM))).await;
    let err = p.ensure_login().await.unwrap_err();
    assert_eq!(
        err.message,
        "rutracker: login failed — login form is showing a CAPTCHA: not authorized"
    );
    let (d, _) = p.login_blocked().unwrap();
    assert!(d > LOGIN_COOLDOWN, "{d:?}");
    // Повтор — сразу отказ, без сети.
    let again = p.ensure_login().await.unwrap_err();
    assert!(
        again
            .message
            .starts_with("rutracker: not retrying login for 2h0m0s"),
        "{again}"
    );
}

#[tokio::test]
async fn a_network_error_on_the_login_post_arms_no_block() {
    // Закрытый порт: POST не дошёл. Паузы нет — следующий вызов входит снова.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::failing());
    let p = Parser::new(ctx);
    for _ in 0..2 {
        let err = p.ensure_login().await.unwrap_err();
        assert_eq!(err.message, "rutracker: login failed: not authorized");
        assert!(p.login_blocked().is_none());
    }
}

// --------------------------------------------------------------- обходы

#[tokio::test]
async fn a_run_that_loses_most_categories_is_an_error() {
    let stub = Arc::new(Mutex::new(Stub {
        forum_broken: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    let (res, err) = p.parse(0).await.unwrap_err();
    assert_eq!(res.status, "error");
    assert_eq!(res.failed, 99);
    assert_eq!(
        err.message,
        "rutracker: 99 of 99 categories failed to fetch"
    );
    // Четыре попытки на раздел.
    assert_eq!(stub.lock().unwrap().pages, 99 * 4);
    let reply = Parsed::reply(Err((res, err)));
    assert_eq!(reply.status, 500);
    assert_eq!(reply.body["status"], "error");
}

#[tokio::test]
async fn a_disabled_tracker_is_not_crawled() {
    let (_d, ctx) = ctx_with("https://rutracker.org", "", FakeFlare::new(None));
    let mut cfg = (*ctx.config()).clone();
    cfg.disable_trackers = vec!["Rutracker".into()];
    ctx.set_config(cfg);
    let p = Parser::new(ctx);
    let res = p.parse(0).await.unwrap();
    assert_eq!(res.status, "disabled");
    assert_eq!(res.per_category, None);
}

fn plant(ctx: &Ctx, tasks: &str) {
    std::fs::create_dir_all(ctx.temp_dir()).unwrap();
    std::fs::write(ctx.temp_dir().join("rutracker_taskParse.json"), tasks).unwrap();
}

fn fail_count(p: &Parser) -> i64 {
    p.lock_tasks()["549"][0].fail_count
}

#[tokio::test]
async fn a_browser_cooldown_does_not_spend_the_page_budget() {
    // Страница за челленджем, браузер не справился: домен в отсрочке, и
    // повтор страницы — отказ этого же процесса. Бюджет страницы цел.
    let stub = Arc::new(Mutex::new(Stub {
        forum_challenged: true,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::failing());
    plant(
        &ctx,
        r#"{"549":[{"updateTime":"0001-01-01T00:00:00","page":0}]}"#,
    );
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    assert_eq!(p.parse_all_task(false).await.unwrap(), "ok");
    assert_eq!(fail_count(&p), 0);

    // Обычная ошибка страницы бюджет тратит.
    {
        let mut s = stub.lock().unwrap();
        s.forum_challenged = false;
        s.forum_broken = true;
    }
    let (_d2, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    plant(
        &ctx,
        r#"{"549":[{"updateTime":"0001-01-01T00:00:00","page":0}]}"#,
    );
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    assert_eq!(p.parse_all_task(false).await.unwrap(), "ok");
    assert_eq!(fail_count(&p), 1);
}

#[tokio::test]
async fn parselatest_defaults_to_five_pages() {
    let stub = Arc::new(Mutex::new(Stub::default()));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    let pages: Vec<String> = (0..8)
        .map(|n| format!(r#"{{"updateTime":"0001-01-01T00:00:00","page":{n}}}"#))
        .collect();
    plant(&ctx, &format!(r#"{{"549":[{}]}}"#, pages.join(",")));
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    assert_eq!(p.parse_latest(0).await.unwrap(), "ok");
    assert_eq!(stub.lock().unwrap().pages, 5);
    assert_eq!(p.parse_latest(-3).await.unwrap(), "ok");
    assert_eq!(stub.lock().unwrap().pages, 10);
}

#[tokio::test]
async fn a_saved_cookie_is_used_only_while_fresh() {
    let (dir, ctx) = ctx_with("https://rutracker.org", "someone", FakeFlare::new(None));
    ctx.fetcher
        .sessions()
        .save_auth("rutracker.org", "bb_session=saved");
    let p = Parser::new(ctx.clone());
    assert_eq!(p.cookie(), "bb_session=saved");
    p.invalidate_cookie();
    assert!(p.cookie().is_empty());
    assert!(
        ctx.fetcher
            .sessions()
            .load_auth("rutracker.org")
            .0
            .is_empty()
    );
    drop(dir);
}

#[tokio::test]
async fn a_run_that_loses_no_more_than_half_is_still_ok() {
    // Разделов parse 99: 49 — ещё не больше половины, 50 — уже больше.
    let quick: Vec<String> = quick_categories().map(str::to_string).collect();
    assert_eq!(quick.len(), 99);
    let stub = Arc::new(Mutex::new(Stub {
        broken: quick[..49].iter().cloned().collect(),
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    let res = p.parse(0).await.unwrap();
    assert_eq!((res.status.as_str(), res.failed), ("ok", 49));

    stub.lock().unwrap().broken.insert(quick[49].clone());
    let (res, err) = p.parse(0).await.unwrap_err();
    assert_eq!((res.status.as_str(), res.failed), ("error", 50));
    assert_eq!(
        err.message,
        "rutracker: 50 of 99 categories failed to fetch"
    );
}

#[tokio::test]
async fn parsealltask_stops_when_a_fresh_login_still_meets_the_form() {
    // Раздел 22 и после свежего входа отдаёт форму входа: дальше обход не
    // идёт, остальные разделы откажут так же.
    let stub = Arc::new(Mutex::new(Stub {
        wall: "22".into(),
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    plant(
        &ctx,
        r#"{"22":[{"updateTime":"0001-01-01T00:00:00","page":0}],"549":[{"updateTime":"0001-01-01T00:00:00","page":0}]}"#,
    );
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    let err = p.parse_all_task(false).await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert!(
        err.message
            .contains("still served the login form after a fresh login"),
        "{err}"
    );
    let s = stub.lock().unwrap();
    assert_eq!((s.logins, s.pages), (1, 2));
}

#[test]
fn an_old_cookie_in_memory_is_not_sent() {
    let (_d, p) = offline_parser("someone");
    assert!(p.accept_login_cookies("bb_session=x", ""));
    assert_eq!(p.cookie(), "bb_session=x");
    p.lock_session().obtained = Instant::now().checked_sub(COOKIE_TTL + Duration::from_secs(1));
    assert!(p.cookie().is_empty());
}

fn with_saved_cookie(age: Duration) -> (tempfile::TempDir, Parser) {
    let dir = tempfile::tempdir().unwrap();
    let saved = std::time::SystemTime::now() - age;
    let unix = saved
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::create_dir_all(dir.path().join("cookie")).unwrap();
    std::fs::write(
        dir.path().join("cookie/rutracker.org.json"),
        format!(r#"{{"domain":"rutracker.org","auth_cookie":"bb_session=saved","auth_saved_at":{unix}}}"#),
    )
    .unwrap();
    let (dir, ctx) = ctx_in(
        dir,
        "https://rutracker.org",
        "someone",
        FakeFlare::new(None),
    );
    (dir, Parser::new(ctx))
}

#[test]
fn a_saved_cookie_older_than_two_hours_is_not_loaded() {
    let (_d, p) = with_saved_cookie(Duration::from_secs(3600));
    assert_eq!(p.cookie(), "bb_session=saved");
    let (_d, p) = with_saved_cookie(COOKIE_TTL + Duration::from_secs(60));
    assert!(p.cookie().is_empty());
}

#[test]
fn requests_go_to_the_alias_when_one_is_set() {
    let mut ts = ulov_config::Config::defaults().trackers.rutracker;
    ts.host = "https://rutracker.org".into();
    ts.alias = " https://rutracker.net ".into();
    assert_eq!(request_host(&ts), "https://rutracker.net");
    ts.alias = "  ".into();
    assert_eq!(request_host(&ts), "https://rutracker.org");
}

// ------------------------------------------------- число страниц разделов

/// Страница опустевшего архива спорта (по образцу «Архив (Хоккей)»,
/// 2026-12-24): пейджер на сотни страниц и 50 тем, но ни одна не раздача —
/// нет `torTopic`, `dl.php`, сидов и размера.
fn archive_page(pages: i64) -> String {
    let row = |id: i64| {
        format!(
            r#"<tr id="tr-{id}" class="hl-tr" data-topic_id="{id}"><td class="vf-col-icon vf-topic-icon-cell"><img class="topic_icon" src="folder.gif"></td><td class="vf-col-t-title tt"><span class="topictitle"><span class="tor-icon tor-approved">&radic;</span>&#0183; <img class="t-icon-attach" src="attach.gif"><a id="tt-{id}" href="viewtopic.php?t={id}" class="topictitle tt-text">Чемпионат мира '12, Все матчи турнира [2012, хоккей, SATRip]</a></span></td><td class="vf-col-replies tCenter med">24</td><td class="vf-col-author tCenter med">автор</td><td class="vf-col-last-post tCenter small nowrap"><p>2020-04-14 11:22</p></td></tr>"#
        )
    };
    let rows: String = (0..50).map(|i| row(4_082_443 + i)).collect();
    format!(
        r#"<html><head><title>Архив (Хоккей) [стр. 1] :: RuTracker.org</title></head><body><p style="float: left">Страница <b>1</b> из <b>{pages}</b></p><table class="vf-table vf-tor forumline forum">{rows}</table></body></html>"#
    )
}

/// Список с одной раздачей; `pages` — число страниц в пейджере.
fn listing_page(cat: &str, id: &str, title: &str, pages: Option<i64>) -> String {
    let pager = pages.map_or_else(String::new, |n| {
        format!(r#"<table><tr><td class="nav">Страница <b>1</b> из <b>{n}</b></td></tr></table>"#)
    });
    format!(
        r#"<html><head><title>rutracker.org</title></head><body><table class="vf-table vf-tor forumline forum"><tr id="tr-{id}" class="hl-tr"><td class="vf-col-t-title tt"><div class="torTopic"><a id="tt-{id}" href="viewtopic.php?t={id}" class="torTopic bold tt-text">{title}</a></div></td><td class="vf-col-tor"><span class="seedmed" title="Seeders"><b>15</b></span> | <span class="leechmed" title="Leechers"><b>2</b></span><a href="dl.php?t={id}" class="small tr-dl dl-stub">20.5&nbsp;GB</a></td><td class="vf-col-last-post"><p>2026-12-18 21:47</p></td></tr></table>{pager}<!-- f={cat} --></body></html>"#
    )
}

/// Ответ на страницу за концом раздела (`start` за последней страницей).
const NOT_FOUND_PAGE: &str = r#"<html><head><title>Информация :: RuTracker.org</title></head><body><table class="forumline message"><tr><th>Информация</th></tr><tr><td><div class="mrg_16">Подходящих тем или сообщений не найдено</div></td></tr></table></body></html>"#;

#[test]
fn page_count_follows_the_pager_and_the_rows() {
    // «Страница 1 из N» — N страниц, 0..N-1; у Go задачи 0..N.
    let rows = listing_page("549", "1", "Фильм / Film [2020, США]", Some(152));
    assert_eq!(effective_page_count(&rows), Some(152));
    // Опустевший архив: сколько бы ни обещал пейджер, страница одна, и с
    // неё ничего не пишется.
    let archive = archive_page(498);
    assert_eq!(effective_page_count(&archive), Some(1));
    let z = TimeZone::fixed(jiff::tz::offset(3));
    assert!(parse_page_html("https://rutracker.org", "2009", &archive, &z).is_empty());
    // Пейджера нет — ничего не урезается.
    assert_eq!(
        effective_page_count(&listing_page("549", "1", "Фильм / Film [2020, США]", None)),
        None
    );
    assert_eq!(effective_page_count(NOT_FOUND_PAGE), None);
    assert_eq!(effective_page_count(""), None);
    assert_eq!(effective_page_count(CF_PAGE), None);
    // «из 0» — одна страница.
    assert_eq!(
        effective_page_count(&listing_page("549", "1", "Фильм", Some(0))),
        Some(1)
    );
}

#[tokio::test]
async fn update_tasks_parse_builds_pages_below_the_count() {
    let mut bodies = std::collections::HashMap::new();
    let root = |cat: &str| (cat.to_string(), "0".to_string());
    // Раздел спорта, который опустел, как архивы: задачи прошлых запусков
    // урезаются до одной.
    bodies.insert(root("2009"), archive_page(475));
    // «из 3»: задачи 0, 1 и 2, а 3 и дальше уходят.
    bodies.insert(
        root("549"),
        listing_page("549", "54901", "Фильм / Film [2020, США]", Some(3)),
    );
    // Без пейджера: страница 0, остальное не трогается.
    bodies.insert(
        root("22"),
        listing_page("22", "2201", "Фильм / Film [2020, США]", None),
    );
    let stub = Arc::new(Mutex::new(Stub {
        bodies,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    let page = |n: i64| format!(r#"{{"updateTime":"0001-01-01T00:00:00","page":{n}}}"#);
    let list = |pages: std::ops::Range<i64>| {
        format!("[{}]", pages.map(page).collect::<Vec<_>>().join(","))
    };
    // Задачи убранных архивов остались с прошлых запусков.
    plant(
        &ctx,
        &format!(
            r#"{{"2009":{},"549":{},"22":[{},{}],"2000":{},"261":{}}}"#,
            list(0..6),
            list(0..8),
            page(0),
            page(4),
            list(0..499),
            list(0..476),
        ),
    );
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    let tasks = p.update_tasks_parse().await.unwrap();
    let pages = |cat: &str| -> Vec<i64> { tasks[cat].iter().map(|t| t.page).collect() };
    assert_eq!(pages("2009"), [0]);
    assert_eq!(pages("549"), [0, 1, 2]);
    assert_eq!(pages("22"), [0, 4]);
    assert_eq!(pages("507"), [0]);
    for cat in ["2000", "1999", "1609", "261"] {
        assert!(!tasks.contains_key(cat), "{cat}");
    }
    assert_eq!(tasks.len(), CATEGORIES.len());
    assert_eq!(stub.lock().unwrap().pages, CATEGORIES.len());
    // То же и на диске.
    let saved = cycle::load_tasks(&p.ctx.temp_dir().join("rutracker_taskParse.json")).unwrap();
    assert_eq!(saved, tasks);
}

#[tokio::test]
async fn a_page_past_the_end_is_settled_as_empty() {
    // Страница за концом раздела отвечает 200 «Подходящих тем или сообщений
    // не найдено»: не форма входа и не челлендж, строк нет. parsealltask
    // засчитывает её пройденной, бюджет неудач не тратится — как в Go.
    let mut bodies = std::collections::HashMap::new();
    bodies.insert(
        ("549".to_string(), "150".to_string()),
        NOT_FOUND_PAGE.to_string(),
    );
    let stub = Arc::new(Mutex::new(Stub {
        bodies,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    plant(
        &ctx,
        r#"{"549":[{"updateTime":"0001-01-01T00:00:00","page":3}]}"#,
    );
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    assert_eq!(p.parse_all_task(false).await.unwrap(), "ok");
    let task = p.lock_tasks()["549"][0].clone();
    assert_eq!((task.page, task.fail_count), (3, 0));
    assert!(task_updated_today(&task, &p.zone));
    assert_eq!(stub.lock().unwrap().pages, 1);
}

#[tokio::test]
async fn tasks_of_removed_forums_are_not_crawled() {
    // Задачи убранных архивов остались в файле с прошлых запусков: до
    // ближайшего `updatetasksparse` их не обходят ни parsealltask, ни
    // parselatest, а из файла они уходят при первой записи задач.
    let stub = Arc::new(Mutex::new(Stub::default()));
    let host = serve(stub.clone()).await;
    let (_d, ctx) = ctx_with(&host, "someone", FakeFlare::new(None));
    let page = |n: i64| format!(r#"{{"updateTime":"0001-01-01T00:00:00","page":{n}}}"#);
    plant(
        &ctx,
        &format!(
            r#"{{"2000":[{},{}],"549":[{}],"1609":[{}]}}"#,
            page(0),
            page(1),
            page(0),
            page(7)
        ),
    );
    let path = ctx.temp_dir().join("rutracker_taskParse.json");
    let p = Parser::new(ctx);
    assert!(p.accept_login_cookies("bb_session=ok", ""));
    assert_eq!(
        p.lock_tasks().keys().collect::<Vec<_>>(),
        ["549"],
        "в памяти — только разделы таблицы"
    );
    assert_eq!(p.parse_latest(5).await.unwrap(), "ok");
    assert_eq!(stub.lock().unwrap().pages, 1);
    assert_eq!(p.parse_all_task(true).await.unwrap(), "ok");
    assert_eq!(stub.lock().unwrap().pages, 2);
    let saved = cycle::load_tasks(&path).unwrap();
    assert_eq!(saved.keys().collect::<Vec<_>>(), ["549"]);
}

#[test]
fn forum_507_titles_follow_the_serial_grammar() {
    // «Теория большого взрыва»: у Go раздела нет, в C# — сериал (`a5ca2f2`).
    let title = "Теория большого взрыва / The Big Bang Theory / Сезон: 12 / Серии: 1-24 из 24 (Марк Сендровски) [2018-2019, США, комедия, WEB-DL 1080p] MVO";
    assert_eq!(
        parse_title("507", title),
        (
            "Теория большого взрыва".into(),
            "The Big Bang Theory".into(),
            2018
        )
    );
    assert_eq!(parse_title("507", title), parse_title("921", title));
    let z = TimeZone::fixed(jiff::tz::offset(3));
    let rows = parse_page_html(
        "https://rutracker.org",
        "507",
        &listing_page("507", "50701", title, None),
        &z,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["types"], serde_json::json!(["serial"]));
    assert_eq!(rows[0]["name"], "Теория большого взрыва");
    assert_eq!(rows[0]["originalname"], "The Big Bang Theory");
    assert_eq!(rows[0]["relased"], 2018);
}
