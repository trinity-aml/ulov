//! Тесты torrentby: снимок `/films/?page=1` из jacred-go
//! (`cron/torrentby/testdata`, без сессии) и путь повторного входа
//! (`relogin_test.go`) против поддельного трекера.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;
use crate::logingate::GUEST_RECOVERY_INTERVAL;

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/torrentby")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

fn utc() -> TimeZone {
    TimeZone::UTC
}

/// Страница участника отличается от гостевой только меню аккаунта; сам
/// каталог тот же — на этом и держится правка.
fn guest_and_authed() -> (String, String) {
    let guest = fixture("films_guest.html");
    let authed = guest.replacen("/login/", "/logout/", 1);
    (guest, authed)
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        Box::pin(async { V1Response::error("no browser in tests") })
    }
    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Трекер, каким его видит страничный путь: каталог целиком и гостям, и
/// участникам, а форма входа выдаёт пару `uid`/`pass` или не выдаёт.
#[derive(Default)]
struct Stub {
    guest: String,
    authed: String,
    login_works: bool,
    always_guest: bool,
    logins: usize,
    pages: usize,
    auth_ok: bool,
}

type Shared = Arc<Mutex<Stub>>;

async fn handle(
    axum::extract::State(s): axum::extract::State<Shared>,
    uri: Uri,
) -> axum::response::Response {
    let mut st = s.lock().unwrap();
    if uri.path().starts_with("/login") {
        st.logins += 1;
        let mut h = HeaderMap::new();
        if st.login_works {
            st.auth_ok = true;
            h.append("set-cookie", "uid=42; path=/".parse().unwrap());
            h.append("set-cookie", "pass=stub; path=/".parse().unwrap());
        }
        return (StatusCode::OK, h).into_response();
    }
    st.pages += 1;
    let page = if st.auth_ok && !st.always_guest {
        st.authed.clone()
    } else {
        st.guest.clone()
    };
    axum::response::Html(page).into_response()
}

struct Env {
    parser: Parser,
    stub: Shared,
    _dir: tempfile::TempDir,
}

async fn env(stub: Stub, user: &str, gate: LoginGate) -> Env {
    let stub = Arc::new(Mutex::new(stub));
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.torrent_by.host = host;
    cfg.trackers.torrent_by.alias = String::new();
    cfg.trackers.torrent_by.login.u = user.into();
    cfg.trackers.torrent_by.login.p = "stub-pass".into();
    cfg.trackers.torrent_by.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), Arc::new(NoFlare));
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    Env {
        parser: Parser::with_gate(ctx, gate),
        stub,
        _dir: dir,
    }
}

impl Env {
    fn counts(&self) -> (usize, usize) {
        let s = self.stub.lock().unwrap();
        (s.logins, s.pages)
    }
}

// ------------------------------------------------------------ снимок страницы

/// Каталог открыт: гостевая страница — полный список, и протухшая сессия
/// видна только по меню аккаунта, а не по форме входа.
#[tokio::test(flavor = "multi_thread")]
async fn guest_listing_is_detected() {
    let (guest, authed) = guest_and_authed();
    let rows = parse_page_html("https://torrent.by", "films", &guest, GoTime::now(), &utc());
    assert_eq!(rows.len(), 100, "every row of the guest listing parses");

    let e = env(Stub::default(), "someuser", LoginGate::new(TRACKER)).await;
    assert!(e.parser.logged_out(&guest), "guest listing not detected");
    assert!(
        !e.parser.logged_out(&authed),
        "a page with /logout was flagged"
    );
    // Регрессия Go: проверка искала action="/login/", а он есть только на
    // странице входа и на списке не сработал бы ни разу.
    assert!(!guest.contains(r#"action="/login/""#));

    // Без логина в конфиге — гостевой режим, проверка выключена.
    let guest_mode = env(Stub::default(), "", LoginGate::new(TRACKER)).await;
    assert!(!guest_mode.parser.logged_out(&guest));
}

#[test]
fn bad_names_and_fallback() {
    assert_eq!(
        replace_bad_names("Ванда/Вижн / WandaVision Ёлки ёж"),
        "ВандаВижн / WandaVision Елки еж"
    );
    assert_eq!(fallback_name("  Имя | x / y"), "Имя");
    assert_eq!(fallback_name("[Сборник] x"), "");
    assert_eq!(
        parse_title("films", "Мятеж / Mutiny (2026, боевик) [WEB-DLRip]"),
        Default::default()
    );
    assert_eq!(
        parse_title("films", "Фильм / Film (2024) [WEB-DL]"),
        ("Фильм".into(), "Film".into(), 2024)
    );
}

#[test]
fn list_dates_are_local_midnight() {
    let plus3 = TimeZone::fixed(jiff::tz::offset(3));
    let t = parse_create_time("2026-08-23", &plus3).unwrap();
    assert_eq!(gotime::format_rfc3339_nano(t), "2026-08-22T21:00:00Z");
    assert!(parse_create_time("2026-02-30", &plus3).is_none());
    assert!(parse_create_time("2024-02-29", &plus3).is_some());
    assert!(parse_create_time("2026-13-01", &plus3).is_none());
    assert!(parse_create_time("", &plus3).is_none());
}

// ------------------------------------------------------- повторный вход

/// Тот же изъян, что стоил mazepa 445 страниц: гостевая страница давала
/// «пусто», и parsealltask засчитывал её пройденной. Здесь это хуже тихого
/// нуля — выброшенная страница была полной.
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
        "stub-user",
        LoginGate::new(TRACKER),
    )
    .await;
    let items = e.parser.parse_page("films", 1).await.expect("parse_page");
    assert_eq!(items.len(), 100, "the guest page was discarded");
}

/// С рабочим входом страничный путь возвращает страницу участника и тратит
/// на это ровно один вход.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_page_triggers_one_re_authentication() {
    let (guest, authed) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            authed,
            login_works: true,
            ..Stub::default()
        },
        "stub-user",
        LoginGate::new(TRACKER),
    )
    .await;
    // Кука есть, но сервер её уже не знает.
    *e.parser.lock_session() = "uid=1; pass=dead".into();
    let items = e.parser.parse_page("films", 1).await.expect("parse_page");
    assert!(!items.is_empty(), "no records after the recovery");
    assert_eq!(
        e.counts(),
        (1, 2),
        "one login; the guest page, then the retry"
    );
    assert_eq!(e.parser.cookie(), "uid=42; pass=stub");
    let (saved, _) = e
        .parser
        .ctx
        .fetcher
        .sessions()
        .load_auth(&e.parser.domain());
    assert_eq!(saved, "uid=42; pass=stub");
}

/// Опасен вход, который *удаётся*, а страница всё равно гостевая: ничего не
/// падает, и пауза после отказа не взводится. Держит только окно
/// восстановления.
#[tokio::test(flavor = "multi_thread")]
async fn guest_recovery_is_rate_limited() {
    let (guest, authed) = guest_and_authed();
    let e = env(
        Stub {
            guest,
            authed,
            login_works: true,
            always_guest: true,
            ..Stub::default()
        },
        "stub-user",
        LoginGate::new(TRACKER),
    )
    .await;
    for page in 0..8 {
        let items = e
            .parser
            .parse_page("films", page)
            .await
            .expect("parse_page");
        assert!(!items.is_empty(), "page {page} returned no records");
    }
    assert_eq!(
        e.counts().0,
        1,
        "a succeeding login is not bounded by the failure cooldown"
    );

    // Окно прошло — вход снова разрешён.
    let short = env(
        Stub {
            guest: fixture("films_guest.html"),
            login_works: true,
            always_guest: true,
            ..Stub::default()
        },
        "stub-user",
        LoginGate::with_windows(
            TRACKER,
            Duration::from_secs(120),
            Duration::from_millis(300),
        ),
    )
    .await;
    short.parser.parse_page("films", 0).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    short.parser.parse_page("films", 1).await.unwrap();
    assert_eq!(short.counts().0, 2);
}

/// Ветка паузы не должна возвращать «всё хорошо»: «нас отвергли две минуты
/// назад» и «мы вошли» — разные ответы.
#[tokio::test(flavor = "multi_thread")]
async fn the_login_cooldown_branch_returns_an_error() {
    let e = env(
        Stub {
            guest: fixture("films_guest.html"),
            ..Stub::default()
        },
        "stub-user",
        LoginGate::new(TRACKER),
    )
    .await;
    let first = e
        .parser
        .ensure_login()
        .await
        .expect_err("a refused login succeeded");
    assert!(first.not_authorized, "{first}");
    assert_eq!(first.message, "torrentby: login failed: not authorized");
    let second = e
        .parser
        .ensure_login()
        .await
        .expect_err("the cooldown branch returned success");
    assert!(second.not_authorized, "{second}");
    assert!(
        second
            .message
            .starts_with("torrentby: login retry held off for "),
        "{second}"
    );
    assert_eq!(e.counts().0, 1, "the cooldown is not holding");

    // Удачный вход паузы не оставляет.
    let ok = env(
        Stub {
            login_works: true,
            ..Stub::default()
        },
        "stub-user",
        LoginGate::with_windows(TRACKER, Duration::from_secs(120), GUEST_RECOVERY_INTERVAL),
    )
    .await;
    ok.parser.ensure_login().await.expect("login");
    ok.parser.invalidate_cookie();
    ok.parser
        .ensure_login()
        .await
        .expect("a login right after a successful one was held off");
    assert_eq!(ok.counts().0, 2);
}

/// Без логина в конфиге вход не пробуется, и это не ошибка.
#[tokio::test(flavor = "multi_thread")]
async fn guest_mode_never_logs_in() {
    let e = env(
        Stub {
            guest: fixture("films_guest.html"),
            login_works: true,
            ..Stub::default()
        },
        "",
        LoginGate::new(TRACKER),
    )
    .await;
    e.parser
        .ensure_login()
        .await
        .expect("guest mode is not an error");
    let items = e.parser.parse_page("films", 0).await.unwrap();
    assert_eq!(items.len(), 100);
    assert_eq!(e.counts(), (0, 1));
}

/// Итог входа не выбрасывается: в Go `ensureLogin` делал `_ = p.takeLogin(ctx)`
/// и ничего не возвращал, так что все четыре операции шли дальше молча.
#[test]
fn every_entrypoint_acts_on_the_login_error() {
    let src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/torrentby.rs"))
            .unwrap();
    let code: String = src
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !code.contains("let _ = self.take_login("),
        "take_login's error is discarded"
    );
    assert!(
        !code.contains("let _ = self.ensure_login("),
        "ensure_login's error is discarded"
    );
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

/// Даты задач — в Asia/Jerusalem, а не в местной зоне (`p.loc` в Go).
/// На машине в той же зоне, что Иерусалим, подмену не отличить; в другой —
/// строка выйдет с чужим смещением.
#[tokio::test(flavor = "multi_thread")]
async fn task_dates_are_in_jerusalem_time() {
    let e = env(Stub::default(), "stub-user", LoginGate::new(TRACKER)).await;
    let jerusalem = TimeZone::get("Asia/Jerusalem").unwrap();
    e.parser
        .lock_tasks()
        .insert("films".into(), vec![Task::new(0)]);
    e.parser.mark_today("films", 0).unwrap();
    let mut want = Task::new(0);
    want.mark_today_in(&jerusalem);
    assert_eq!(e.parser.lock_tasks()["films"][0], want);
    assert!(want.updated_today_in(&jerusalem));
}
