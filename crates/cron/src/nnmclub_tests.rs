//! Тесты nnmclub: перенос `nnmclub_test.go` (снимок портала
//! `portal_c10_guest.html` без сессии, двусторонняя проверка гостя,
//! восстановление) и то, чего Go-шные тесты не касаются, потому что там вход
//! запустил бы настоящий Chrome: вход через поддельный браузер, Turnstile,
//! ограничение частоты, разбор дат и задач.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::IntoResponse;
use ulov_fetch::flare::{BoxFuture, Cookie, Solution, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;
use crate::logingate::GUEST_RECOVERY_INTERVAL;

fn fixture_bytes(name: &str) -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nnmclub")
        .join(name);
    std::fs::read(p).unwrap()
}

fn replace_once(b: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let i = b
        .windows(from.len())
        .position(|w| w == from)
        .expect("the fixture no longer carries what the derivation replaces");
    [&b[..i], to, &b[i + from.len()..]].concat()
}

/// Страница участника выводится из гостевой одной заменой: форма входа в
/// боковой панели — ссылка на выход. Замер Go 2026-11-27 на живом c=10:
/// `login.php?logout=` 0/1, `action="login.php"` 1/0, `NNM-Club</title>` 1/1,
/// magnet 25/25 (гость/участник).
fn guest_and_authed() -> (Vec<u8>, Vec<u8>) {
    let guest = fixture_bytes("portal_c10_guest.html");
    let authed = replace_once(
        &guest,
        br#"action="login.php""#,
        br#"href="login.php?logout=1""#,
    );
    (guest, authed)
}

/// Браузер: на любой запрос — страница входа с куками, UA и токеном.
struct FakeFlare {
    calls: Mutex<usize>,
    form: String,
    cookies: Vec<(&'static str, &'static str)>,
    user_agent: String,
    token: String,
}

impl Default for FakeFlare {
    fn default() -> FakeFlare {
        FakeFlare {
            calls: Mutex::new(0),
            form: LOGIN_FORM.into(),
            cookies: vec![("cf_clearance", "cf"), ("phpbb2mysql_4_sid", "anon")],
            user_agent: "Mozilla/5.0 FakeBrowser".into(),
            token: "TT".into(),
        }
    }
}

impl FakeFlare {
    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl FlareBackend for FakeFlare {
    fn request(&self, req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        *self.calls.lock().unwrap() += 1;
        let sol = Solution {
            url: req.url,
            status: 200,
            response: self.form.clone(),
            cookies: self
                .cookies
                .iter()
                .map(|(n, v)| Cookie {
                    name: n.to_string(),
                    value: v.to_string(),
                    domain: String::new(),
                    path: "/".into(),
                })
                .collect(),
            user_agent: self.user_agent.clone(),
            turnstile_token: self.token.clone(),
        };
        Box::pin(async move {
            V1Response {
                status: "ok".into(),
                message: String::new(),
                solution: Some(sol),
            }
        })
    }
    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

const LOGIN_FORM: &str = r#"<html><form action="login.php" method="post">
<input type="hidden" name="redirect" value="index.php?x=1">
<INPUT TYPE='hidden' name='creation_time' value='1700000000'>
<input type="hidden" value="tok&amp;en" name="form_token">
<input type="hidden" name="sid" value="anon">
<input type="text" name="username"><input type="password" name="password">
<div class="cf-turnstile" data-sitekey="x"></div></form></html>"#;

/// Запрос формы входа, каким его увидел сервер.
#[derive(Default, Clone)]
struct LoginRequest {
    body: String,
    cookie: String,
    user_agent: String,
    referer: String,
    origin: String,
    content_type: String,
}

/// Портал: гостям и участникам одни и те же раздачи; форма входа выдаёт
/// куки phpBB или не выдаёт.
#[derive(Default)]
struct Stub {
    guest: Vec<u8>,
    authed: Vec<u8>,
    login_works: bool,
    /// Вход выдаёт одну куку `sid`, без `phpbb2mysql_*`.
    sid_only: bool,
    always_guest: bool,
    logins: usize,
    pages: usize,
    auth_ok: bool,
    last_login: Option<LoginRequest>,
}

type Shared = Arc<Mutex<Stub>>;

async fn handle(
    axum::extract::State(s): axum::extract::State<Shared>,
    method: Method,
    uri: Uri,
    h: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let mut st = s.lock().unwrap();
    if uri.path() == "/forum/login.php" && method == Method::POST {
        st.logins += 1;
        let get = |k: header::HeaderName| {
            h.get_all(k)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect::<Vec<_>>()
                .join("; ")
        };
        st.last_login = Some(LoginRequest {
            body: String::from_utf8_lossy(&body).into_owned(),
            cookie: get(header::COOKIE),
            user_agent: get(header::USER_AGENT),
            referer: get(header::REFERER),
            origin: get(header::ORIGIN),
            content_type: get(header::CONTENT_TYPE),
        });
        let mut out = HeaderMap::new();
        if st.sid_only {
            st.auth_ok = true;
            out.append(header::SET_COOKIE, "sid=abc; path=/".parse().unwrap());
            return (StatusCode::FOUND, out).into_response();
        }
        if st.login_works {
            st.auth_ok = true;
            out.append(
                header::SET_COOKIE,
                "phpbb2mysql_4_sid=auth; path=/".parse().unwrap(),
            );
            out.append(
                header::SET_COOKIE,
                "phpbb2mysql_4_data=auth; path=/".parse().unwrap(),
            );
            out.insert(header::LOCATION, "/forum/index.php".parse().unwrap());
            return (StatusCode::FOUND, out).into_response();
        }
        return (StatusCode::OK, out).into_response();
    }
    st.pages += 1;
    let page = if st.auth_ok && !st.always_guest {
        st.authed.clone()
    } else {
        st.guest.clone()
    };
    page.into_response()
}

struct Env {
    parser: Parser,
    stub: Shared,
    flare: Arc<FakeFlare>,
    host: String,
    _dir: tempfile::TempDir,
}

struct Opts {
    user: &'static str,
    gate: LoginGate,
    flare: FakeFlare,
    backoff: Duration,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts {
            user: "stub-user",
            gate: LoginGate::new(TRACKER),
            flare: FakeFlare::default(),
            backoff: Duration::from_secs(30),
        }
    }
}

async fn env(stub: Stub, o: Opts) -> Env {
    let stub = Arc::new(Mutex::new(stub));
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    let t = &mut cfg.trackers.nnm_club;
    t.host = host.clone();
    t.alias = String::new();
    t.login.u = o.user.into();
    t.login.p = "stub pass&=".into();
    t.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let flare = Arc::new(o.flare);
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), flare.clone());
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    Env {
        parser: Parser::with_windows(ctx, o.gate, o.backoff),
        stub,
        flare,
        host,
        _dir: dir,
    }
}

impl Env {
    fn counts(&self) -> (usize, usize) {
        let s = self.stub.lock().unwrap();
        (s.logins, s.pages)
    }

    fn last_login(&self) -> LoginRequest {
        self.stub
            .lock()
            .unwrap()
            .last_login
            .clone()
            .expect("no login request")
    }

    fn saved(&self) -> String {
        self.parser
            .ctx
            .fetcher
            .sessions()
            .load_auth(&self.parser.domain())
            .0
    }
}

/// Пауза входа взведена: `ensure_login` ответит отсрочкой, не трогая сеть.
fn arm_gate_failure(p: &Parser) {
    let _ = p
        .gate
        .note::<()>(Err(CronError::new("refused, for the test")));
}

fn plus3() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

// ------------------------------------------------------------ снимок портала

/// Проверка была мёртвой: гостевая страница несёт `NNM-Club</title>` и
/// потому не доходила до поиска формы входа, стоявшего внутри ветки «не
/// nnmclub».
#[test]
fn the_guest_portal_passes_the_marker() {
    let guest = decode_cp1251(&fixture_bytes("portal_c10_guest.html"));
    assert!(guest.contains(VALID_MARKER));
    let rows = parse_page_html("https://nnmclub.to", "10", &guest, GoTime::now(), &plus3());
    assert_eq!(rows.len(), 25, "every row of the guest portal parses");
}

/// С двух сторон, и в обе стороны: гость должен опознаваться, а участник —
/// никогда, иначе каждая страница уходила бы в повторный вход.
#[tokio::test(flavor = "multi_thread")]
async fn the_guest_check_is_two_sided() {
    let (guest, authed) = guest_and_authed();
    let (guest, authed) = (decode_cp1251(&guest), decode_cp1251(&authed));
    let e = env(Stub::default(), Opts::default()).await;
    assert!(
        e.parser.logged_out(&guest),
        "the guest portal is not detected"
    );
    assert!(
        !e.parser.logged_out(&authed),
        "an authorized portal is flagged"
    );
    // Оба признака сразу (боковая панель, подвал) — не гость.
    let both = r#"<a href="login.php?logout=1">exit</a><form action="login.php">"#;
    assert!(!e.parser.logged_out(both), "the check is one-sided");
    assert!(!e.parser.logged_out("<html>no account markers</html>"));

    let guest_mode = env(
        Stub::default(),
        Opts {
            user: "",
            ..Opts::default()
        },
    )
    .await;
    assert!(!guest_mode.parser.logged_out(&guest), "fires with no login");
}

// ------------------------------------------------------- повторный вход

/// Гостевая страница не выбрасывается: в ней те же 25 раздач с magnet, а
/// «пусто» `parsealltask` засчитал бы пройденной страницей.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_page_is_parsed_not_discarded() {
    let (guest, authed) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            authed,
            always_guest: true,
            ..Stub::default()
        },
        Opts::default(),
    )
    .await;
    arm_gate_failure(&e.parser);
    let items = e.parser.parse_page("10", 0).await.expect("parse_page");
    assert_eq!(items.len(), 25, "the guest page was discarded");
    assert_eq!(e.counts().0, 0);
    assert_eq!(e.flare.calls(), 0, "the browser was asked for a login");
}

/// Повторный вход ограничен окном восстановления, а не попыткой на страницу.
#[tokio::test(flavor = "multi_thread")]
async fn the_recovery_is_gated_by_the_window() {
    let (guest, authed) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            authed,
            always_guest: true,
            ..Stub::default()
        },
        Opts::default(),
    )
    .await;
    assert!(e.parser.gate.begin_recovery(), "a fresh gate refused");
    for page in 0..6 {
        let items = e.parser.parse_page("10", page).await.unwrap();
        assert!(!items.is_empty(), "page {page} returned no records");
    }
    assert_eq!(e.counts(), (0, 6), "a refetch inside the closed window");
    assert_eq!(e.flare.calls(), 0);
}

/// Чужая страница (челлендж, заглушка) — ошибка с причиной, а не «пусто».
#[tokio::test(flavor = "multi_thread")]
async fn a_non_nnmclub_body_is_an_error() {
    let e = env(
        Stub {
            guest: b"<html><body>not an nnmclub page at all</body></html>".to_vec(),
            ..Stub::default()
        },
        Opts::default(),
    )
    .await;
    arm_gate_failure(&e.parser);
    let err = e.parser.parse_page("10", 0).await.unwrap_err();
    assert!(err.message.contains("not an nnmclub page"), "{err}");
}

/// Мёртвая сессия: гостевая страница, один вход через браузер, повтор
/// страницы уже участником.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_session_recovers_with_one_login() {
    let (guest, authed) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            authed,
            login_works: true,
            ..Stub::default()
        },
        Opts::default(),
    )
    .await;
    *e.parser.lock_session() = "phpbb2mysql_4_sid=dead".into();
    let items = e.parser.parse_page("10", 0).await.expect("parse_page");
    assert_eq!(items.len(), 25);
    assert_eq!(
        e.counts(),
        (1, 2),
        "one login; the guest page, then the retry"
    );
    assert!(e.parser.cookie().contains("phpbb2mysql_4_sid=auth"));
    assert_eq!(e.saved(), e.parser.cookie());
}

// ------------------------------------------------------------------- вход

/// Форма входа — как у Go: скрытые поля со страницы браузера, токен
/// Turnstile, `login` байтами CP1251, ключи по алфавиту; куки и UA браузера,
/// Referer и Origin. Сессия — куки браузера, поверх них куки phpBB.
#[tokio::test(flavor = "multi_thread")]
async fn login_posts_the_browser_form() {
    let e = env(
        Stub {
            login_works: true,
            ..Stub::default()
        },
        Opts::default(),
    )
    .await;
    e.parser.ensure_login().await.expect("login");
    let r = e.last_login();
    assert_eq!(
        r.body,
        "autologin=on&cf-turnstile-response=TT&creation_time=1700000000&form_token=tok%26en\
         &login=%C2%F5%EE%E4&password=stub+pass%26%3D&redirect=index.php%3Fx%3D1&username=stub-user"
    );
    let cookies: Vec<&str> = r.cookie.split(';').map(str::trim).collect();
    assert!(cookies.contains(&"cf_clearance=cf"), "{cookies:?}");
    assert!(cookies.contains(&"phpbb2mysql_4_sid=anon"), "{cookies:?}");
    assert_eq!(r.user_agent, "Mozilla/5.0 FakeBrowser");
    assert_eq!(r.referer, format!("{}/forum/login.php", e.host));
    assert_eq!(r.origin, e.host);
    assert_eq!(r.content_type, "application/x-www-form-urlencoded");
    // Сначала сессия браузера (её не было — решение), затем страница входа.
    assert_eq!(e.flare.calls(), 2);

    let want = merge_cookies(
        "cf_clearance=cf; phpbb2mysql_4_sid=anon",
        "phpbb2mysql_4_sid=auth; phpbb2mysql_4_data=auth",
    );
    assert_eq!(e.parser.cookie(), want);
    assert_eq!(e.saved(), want);
}

/// Виджет Turnstile без токена — интерактивный челлендж: форма не уходит, и
/// дальше держит пауза после отказа.
#[tokio::test(flavor = "multi_thread")]
async fn a_turnstile_without_a_token_is_refused() {
    let e = env(
        Stub {
            login_works: true,
            ..Stub::default()
        },
        Opts {
            flare: FakeFlare {
                token: String::new(),
                ..FakeFlare::default()
            },
            ..Opts::default()
        },
    )
    .await;
    let err = e.parser.ensure_login().await.unwrap_err();
    assert_eq!(
        err.message,
        "nnmclub: turnstile interactive challenge required"
    );
    assert_eq!(e.counts().0, 0, "the form was posted");
    let again = e.parser.ensure_login().await.unwrap_err();
    assert!(
        again
            .message
            .starts_with("nnmclub: login retry held off for "),
        "{again}"
    );
}

/// Отвергнутый вход — «not authorized», но обход идёт гостем: портал открыт.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_login_leaves_a_guest_crawl() {
    let (guest, authed) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            authed,
            ..Stub::default()
        },
        Opts::default(),
    )
    .await;
    let err = e.parser.ensure_login().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert_eq!(err.message, "nnmclub: login failed: not authorized");
    let res = e.parser.parse(0).await.map_err(|(_, e)| e).expect("parse");
    assert_eq!(res.status, "ok");
    // Раздел 10 — снимок; остальные разделы того же заглушечного портала
    // разбираются по своим правилам, но magnet и даты те же.
    assert!(res.fetched >= 25, "{}", res.fetched);
    assert_eq!(e.counts().0, 1, "the cooldown let a second login through");
}

/// Успех входа — любая кука с `phpbb2mysql` или `sid=`: так в Go.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_sid_cookie_is_a_login() {
    let e = env(
        Stub {
            sid_only: true,
            ..Stub::default()
        },
        Opts::default(),
    )
    .await;
    e.parser
        .ensure_login()
        .await
        .expect("a sid cookie was refused");
    assert!(
        e.parser.cookie().contains("sid=abc"),
        "{}",
        e.parser.cookie()
    );
}

/// `parselatest` без `pages` — по 5 страниц с начала каждого раздела.
#[tokio::test(flavor = "multi_thread")]
async fn parselatest_defaults_to_five_pages() {
    let (guest, _) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            ..Stub::default()
        },
        Opts {
            user: "",
            ..Opts::default()
        },
    )
    .await;
    e.parser
        .lock_tasks()
        .insert("10".into(), (0..8).rev().map(Task::new).collect());
    let out = e.parser.parse_latest(0).await.expect("parse_latest");
    assert_eq!(out, "10 - 0\n10 - 1\n10 - 2\n10 - 3\n10 - 4\n");
    assert_eq!(e.counts(), (0, 5));
}

/// Без логина в конфиге вход не пробуется, и это не ошибка.
#[tokio::test(flavor = "multi_thread")]
async fn guest_mode_never_logs_in() {
    let (guest, _) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            login_works: true,
            ..Stub::default()
        },
        Opts {
            user: "",
            ..Opts::default()
        },
    )
    .await;
    e.parser.ensure_login().await.expect("guest mode");
    assert_eq!(e.parser.parse_page("10", 0).await.unwrap().len(), 25);
    assert_eq!(e.counts(), (0, 1));
    assert_eq!(e.flare.calls(), 0);
}

/// Удачный вход паузы не оставляет.
#[tokio::test(flavor = "multi_thread")]
async fn a_successful_login_leaves_no_cooldown() {
    let e = env(
        Stub {
            login_works: true,
            ..Stub::default()
        },
        Opts {
            gate: LoginGate::with_windows(
                TRACKER,
                Duration::from_secs(120),
                GUEST_RECOVERY_INTERVAL,
            ),
            ..Opts::default()
        },
    )
    .await;
    e.parser.ensure_login().await.expect("login");
    e.parser.invalidate_cookie();
    e.parser
        .ensure_login()
        .await
        .expect("a login right after a successful one was held off");
    assert_eq!(e.counts().0, 2);
}

/// Итог входа не выбрасывается ни в одной операции.
#[test]
fn every_entrypoint_acts_on_the_login_error() {
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/nnmclub.rs"))
        .unwrap();
    let code: String = src
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!code.contains("let _ = self.take_login("));
    assert!(!code.contains("let _ = self.ensure_login("));
    for decl in [
        "pub async fn parse(",
        "pub async fn parse_all_task(",
        "pub async fn parse_latest(",
        "pub async fn update_tasks_parse(",
    ] {
        let i = code
            .find(decl)
            .unwrap_or_else(|| panic!("{decl} not found"));
        let body = &code[i + decl.len()..];
        let end = ["\n    pub ", "\n    fn ", "\n    async fn "]
            .iter()
            .filter_map(|m| body.find(m))
            .min()
            .unwrap_or(body.len());
        assert!(
            body[..end].contains("self.login_or_guest().await"),
            "{decl} does not log in"
        );
    }
    let helper = &code[code.find("async fn login_or_guest(").unwrap()..];
    assert!(helper[..300].contains("if let Err(e) = self.ensure_login().await"));
}

// ------------------------------------------------- ограничение частоты

/// Ответ про «500 страниц портала» — ошибка страницы (её повторят), и
/// следующие 4 запроса ждут лишнее.
#[tokio::test(flavor = "multi_thread")]
async fn the_rate_limit_page_arms_the_throttle() {
    let faq = format!(
        "<html><title>FAQ :: NNM-Club</title><a href=\"{RATE_LIMIT_MARKER}\">500</a></html>"
    );
    let e = env(
        Stub {
            guest: faq.into_bytes(),
            ..Stub::default()
        },
        Opts {
            backoff: Duration::from_millis(7),
            ..Opts::default()
        },
    )
    .await;
    assert_eq!(e.parser.throttle_extra(), Duration::ZERO);
    let err = e.parser.parse_page("10", 3).await.unwrap_err();
    assert_eq!(
        err.message,
        "nnmclub: rate-limited (server returned 500-page FAQ for cat=10 page=3)"
    );
    for _ in 0..4 {
        assert_eq!(e.parser.throttle_extra(), Duration::from_millis(7));
    }
    assert_eq!(e.parser.throttle_extra(), Duration::ZERO);
}

// ------------------------------------------------------------ разбор

#[test]
fn list_dates_parse_like_go() {
    let tz = plus3();
    let at = |v: &str| parse_create_time(v, &tz).map(gotime::format_rfc3339_nano);
    assert_eq!(
        at("27 Ноя 2026 06:05:34").as_deref(),
        Some("2026-11-27T03:05:34Z")
    );
    assert_eq!(
        at("01 января 2025 10:00:00").as_deref(),
        Some("2025-01-01T07:00:00Z")
    );
    assert_eq!(
        at("15 Мая 2026 9:05:07").as_deref(),
        Some("2026-05-15T06:05:07Z"),
        "one-digit hour"
    );
    assert_eq!(
        at("15 ДЕК 2026 23:59:59").as_deref(),
        Some("2026-12-15T20:59:59Z")
    );
    assert!(at("29 Фев 2024 10:00:00").is_some());
    for bad in [
        "5 Ноя 2026 06:05:34",
        "31 Фев 2024 10:00:00",
        "15 Май 2026 24:00:00",
        "15 Дек 2026 10:00",
        "15 Дек 2026 10:00:60",
        "15 Дек 2026 10:60:00",
        "15 Xyz 2026 10:00:00",
        "15 Дек 2026 10:00:00:00",
        "015 Дек 2026 10:00:00",
        "",
    ] {
        assert_eq!(at(bad), None, "{bad}");
    }
    // Макет Go: пробел съедает любую серию пробелов, после секунд — дробь.
    assert_eq!(
        parse_dmy_hms("15.12.2026   10:00:00"),
        Some((2026, 12, 15, 10, 0, 0, 0))
    );
    assert_eq!(
        parse_dmy_hms("15.12.2026 10:00:00.5"),
        Some((2026, 12, 15, 10, 0, 0, 500_000_000))
    );
    assert_eq!(
        parse_dmy_hms("15.12.2026 10:00:00,123456789123"),
        Some((2026, 12, 15, 10, 0, 0, 123_456_789))
    );
    assert_eq!(parse_dmy_hms("15.12.2026 10:00:00."), None);
    // strings.NewReplacer: один проход, в каждой позиции — первая пара по
    // порядку; последовательные замены дали бы « янв.05.».
    assert_eq!(go_replace(" янв мая ", &MONTHS), ".01.мая ");
}

/// Время задачи без смещения — UTC (`time.Parse`), а не зона парсера, как у
/// torrentby. 23:30 вчерашнего дня по UTC — в Иерусалиме уже сегодня.
#[test]
fn task_times_without_an_offset_are_utc() {
    let utc = |v: &str| parse_task_time(v).map(gotime::format_rfc3339_nano);
    assert_eq!(
        utc("2026-12-19T00:30:00").as_deref(),
        Some("2026-12-19T00:30:00Z")
    );
    assert_eq!(utc("2026-12-19").as_deref(), Some("2026-12-19T00:00:00Z"));
    assert_eq!(
        utc("2026-12-19T00:00:00+02:00").as_deref(),
        Some("2026-12-18T22:00:00Z")
    );
    assert_eq!(utc(" 2026-12-19"), None, "time.Parse does not trim");
    assert_eq!(utc("2026-02-30"), None);
    assert_eq!(utc(""), None);

    let jerusalem = TimeZone::get("Asia/Jerusalem").unwrap();
    let now = jiff::Timestamp::now().to_zoned_datetime(jerusalem.clone());
    // В первые часы суток по Иерусалиму «вчера 23:30 UTC» ещё не сегодня.
    if now.hour() >= 4 {
        let yesterday = now.date().yesterday().unwrap();
        let t = Task {
            update_time: format!("{yesterday}T23:30:00"),
            ..Task::new(0)
        };
        assert!(updated_today(&t, &jerusalem), "read in UTC");
        assert!(
            !t.updated_today_in(&jerusalem),
            "torrentby reads it in the zone"
        );
    }
    let never = Task {
        update_time: NEVER.into(),
        ..Task::new(0)
    };
    assert!(!updated_today(&never, &jerusalem));
}

/// Даты задач — в Asia/Jerusalem, а не в местной зоне.
#[tokio::test(flavor = "multi_thread")]
async fn task_dates_are_in_jerusalem_time() {
    let e = env(Stub::default(), Opts::default()).await;
    let jerusalem = TimeZone::get("Asia/Jerusalem").unwrap();
    e.parser
        .lock_tasks()
        .insert("10".into(), vec![Task::new(0)]);
    e.parser.mark_today("10", 0).unwrap();
    let mut want = Task::new(0);
    want.mark_today_in(&jerusalem);
    assert_eq!(e.parser.lock_tasks()["10"][0], want);
    assert!(updated_today(&want, &jerusalem));
}

#[test]
fn hidden_inputs_like_go() {
    let got = extract_hidden_inputs(LOGIN_FORM);
    let want: BTreeMap<String, String> = [
        ("creation_time", "1700000000"),
        ("form_token", "tok&en"),
        ("redirect", "index.php?x=1"),
        ("sid", "anon"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    assert_eq!(got, want);
    // Видимые поля и поля без имени не берутся.
    assert!(
        extract_hidden_inputs(
            r#"<input type="text" name="u" value="x"><input type="hidden" value="y">"#
        )
        .is_empty()
    );
}

/// Сиды сверх int64: `strconv.Atoi` отдаёт предел. В базу такая строка через
/// эталон не идёт: Go, прочитав бакет, хранит число как float64.
#[test]
fn seeders_overflow_clamps() {
    let row = |sid: &str| {
        format!(
            r#"<td valign="top" width="80%"><table width="100%" class="pline"><a class="pgenmed" href="viewtopic.php?t=1">Имя / Name (2020)</a></h2></td><span class="genmed"> <b>u</b> | 27 Ноя 2026 06:05:34</span> | <span class="tit"></span><a href="magnet:?xt=urn:btih:1"></a><span class="pcomm bold">1 GB</span><span title="Раздающих">&nbsp;{sid}</span><span title="Качают">&nbsp;007</span><div class="paginport nav">"#
        )
    };
    let rows = parse_page_html(
        "https://nnmclub.to",
        "10",
        &row("99999999999999999999"),
        GoTime::now(),
        &plus3(),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sid"], serde_json::json!(i64::MAX));
    assert_eq!(rows[0]["pir"], serde_json::json!(7));
}

#[test]
fn bad_names_fallback_and_peek() {
    assert_eq!(replace_bad_names("Ёлки ёж"), "Елки еж");
    assert_eq!(fallback_name("  Имя | x / y"), "Имя");
    assert_eq!(fallback_name("[Сборник] x"), "");
    assert_eq!(
        peek("<a href=\"index.php?sid=0123abcdef\">", 600),
        "<a href=\"index.php?sid=…\">"
    );
    assert_eq!(peek("абв", 3), "а", "cut on a char boundary");
}
