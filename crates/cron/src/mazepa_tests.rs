//! Тесты mazepa: снимки страниц из jacred-go (`cron/mazepa/testdata`) и путь
//! повторного входа (`relogin_test.go`) против поддельного трекера.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;
use crate::cycle::FAIL_BUDGET;
use crate::logingate::GUEST_RECOVERY_INTERVAL;

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mazepa")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

fn rows(body: &str) -> Vec<&str> {
    ROW.find_iter(body).map(|m| m.as_str()).collect()
}

// ------------------------------------------------------------ снимки страниц

/// Регрессия Go: строки разбирались, но magnet в списке пропал, и строка без
/// magnet отбрасывалась. Все 50 строк выпадали, а обход докладывал
/// `fetched=0 failed=0` — неотличимо от тихого дня на трекере.
#[test]
fn listing_has_no_magnets_but_keeps_attachments() {
    let body = fixture("forum_f12.html");
    assert_eq!(
        MAGNET.find_iter(&body).count(),
        0,
        "fixture no longer captures the regression"
    );
    let rows = rows(&body);
    assert_eq!(rows.len(), 50);
    let with_attachment = rows.iter().filter(|b| DL.is_match(b)).count();
    assert_eq!(
        with_attachment, 50,
        "rows without a dl.php attachment would be dropped"
    );
}

#[test]
fn row_fields_survive_the_new_markup() {
    let body = fixture("forum_f12.html");
    let rows = rows(&body);
    let titles = rows
        .iter()
        .filter(|b| TITLE.captures(b).is_some_and(|c| !c[1].trim().is_empty()))
        .count();
    let ids = rows.iter().filter(|b| TOPIC_ID.is_match(b)).count();
    let seeds = rows.iter().filter(|b| SEED.is_match(b)).count();
    let sizes = rows
        .iter()
        .filter(|b| !parse_size_name(b).is_empty())
        .count();
    assert_eq!((ids, seeds, sizes), (50, 50, 50));
    assert!(titles >= 45, "titles: {titles}");
}

/// id вложения — не id темы: перепутав их, парсер скачал бы не тот файл.
#[test]
fn attachment_id_is_distinct_from_topic_id() {
    let body = fixture("forum_f12.html");
    let rows = rows(&body);
    let same = rows
        .iter()
        .filter(|b| match (TOPIC_ID.captures(b), DL.captures(b)) {
            (Some(t), Some(a)) => t[1] == a[1],
            _ => false,
        })
        .count();
    assert_ne!(same, rows.len(), "dlRe is probably matching the wrong link");
}

/// Гостю mazepa тоже отдаёт список целиком, поэтому «отрисовалась ли
/// страница» гостя от участника не отличает, а формы входа нет ни там, ни там.
#[test]
fn guest_listing_is_detected() {
    let guest = fixture("forum_f12_guest.html");
    let authed = fixture("forum_f12.html");
    assert!(
        !rows(&guest).is_empty(),
        "guest fixture no longer represents the failure"
    );
    assert!(logged_out(&guest));
    assert!(!logged_out(&authed), "every page would trigger a re-login");
    for body in [&guest, &authed] {
        assert!(!body.contains(r#"action="login.php""#));
    }
}

#[test]
fn names_dates_sizes() {
    let cases = [
        (
            "Тенет / Tenet (2020) BDRemux 1080p Ukr/Eng [IMAX Edition]",
            "Тенет",
            "Tenet",
            2020,
        ),
        (
            "Поговори зі мною / Говори до мене / Talk to Me (2022) BDRip 1080p Ukr/Eng",
            "Поговори зі мною",
            "Talk to Me",
            2022,
        ),
        (
            "Гітлер: Сходження диявола / Hitler: The Rise of Evil (Міні серіал) (2003) BDRip",
            "Гітлер: Сходження диявола",
            "Hitler: The Rise of Evil (Міні серіал)",
            2003,
        ),
        (
            "Ходячі мерці / The Walking Dead S01E02 Сезон 1 (2010)",
            "Ходячі мерці",
            "The Walking Dead",
            2010,
        ),
        (
            "Без року / No Year [WEB-DL 720p] x265",
            "Без року",
            "No Year",
            0,
        ),
        (
            "Тільки кирилиця (2001)",
            "Тільки кирилиця",
            "Тільки кирилиця",
            2001,
        ),
        (" / (1999)", " / (1999)", " / (1999)", 1999),
    ];
    for (title, name, original, year) in cases {
        assert_eq!(
            parse_names_advanced(title),
            (name.to_string(), original.to_string(), year),
            "{title}"
        );
    }
    assert_eq!(clean_title("Name [S01] | x264 HEVC"), "Name");

    let d = |s: &str| parse_mazepa_date(s).map(gotime::format_rfc3339_nano);
    assert_eq!(
        d("19 Лип 2026, 19:45").as_deref(),
        Some("2026-07-19T19:45:00Z")
    );
    assert_eq!(
        d(" 1 сiч 2026, 7:05 ").as_deref(),
        Some("2026-01-01T07:05:00Z")
    );
    assert_eq!(
        d("31 лис 2026, 25:00").as_deref(),
        Some("2026-12-02T01:00:00Z")
    );
    for bad in [
        "Сьогодні 13:28",
        "0 лип 2026, 10:00",
        "19 липня 2026, 19:45",
        "",
    ] {
        assert_eq!(d(bad), None, "{bad}");
    }

    assert_eq!(parse_size_name(">37.24&nbsp;GB<"), "37.24 GB");
    assert_eq!(parse_size_name("1,5 ТБx"), "1,5 ТБ");
    assert_eq!(
        parse_size_name("1,5 ТБ"),
        "",
        "Go's \\b after Cyrillic is no boundary"
    );

    let hash = "a".repeat(40);
    assert_eq!(
        normalize_magnet(&format!(
            "magnet:?xt=urn:btih:{hash}&amp;dn=x&amp;tr=http://t/?uk=SECRET"
        )),
        format!("magnet:?xt=urn:btih:{hash}")
    );
    assert_eq!(
        normalize_magnet("magnet:?xt=urn:btih:abcdefghijklmnopqrstuvwxyz234567"),
        "magnet:?xt=urn:btih:abcdefghijklmnopqrstuvwxyz234567"
    );
    assert_eq!(normalize_magnet("magnet:?dn=x"), "");
    assert_eq!(quality_of("x 4K HDR"), 2160);
    assert_eq!(quality_of("x 1080i"), 480);
}

// ------------------------------------------------------------ повторный вход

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

/// Трекер, каким его видит путь повторного входа: список отдаётся и гостям, и
/// участникам, а форма входа выдаёт куку `bb_` или не выдаёт.
#[derive(Default)]
struct Stub {
    guest: String,
    authed: String,
    login_works: bool,
    always_guest: bool,
    logins: usize,
    pages: usize,
    auth_ok: bool,
    login_body: String,
}

type Shared = Arc<Mutex<Stub>>;

/// Самый маленький `.torrent`, у которого есть infohash.
fn minimal_torrent() -> Vec<u8> {
    b"d4:infod6:lengthi1e4:name4:test12:piece lengthi16384e6:pieces20:01234567890123456789ee"
        .to_vec()
}

async fn handle(
    axum::extract::State(s): axum::extract::State<Shared>,
    uri: Uri,
    body: String,
) -> axum::response::Response {
    let mut st = s.lock().unwrap();
    if uri.path() == "/login.php" {
        st.logins += 1;
        st.login_body = body;
        let mut h = HeaderMap::new();
        if st.login_works {
            st.auth_ok = true;
            h.append(
                "set-cookie",
                "bb_session=stub-session; path=/".parse().unwrap(),
            );
            h.append("set-cookie", "bb_data=stub-data; path=/".parse().unwrap());
        }
        return (StatusCode::OK, h).into_response();
    }
    if uri.path().starts_with("/dl.php") {
        return minimal_torrent().into_response();
    }
    st.pages += 1;
    let page = if st.auth_ok && !st.always_guest {
        st.authed.clone()
    } else {
        st.guest.clone()
    };
    axum::response::Html(page).into_response()
}

/// Шапка страницы (в ней меню аккаунта) и ровно одна строка: строки
/// проверяются на снимках, а здесь каждая стоила бы скачивания.
fn one_row(body: &str) -> String {
    let rows = rows(body);
    let mut out = body.to_string();
    for row in &rows[1..] {
        out = out.replacen(row, "", 1);
    }
    out
}

struct Env {
    parser: Parser,
    stub: Shared,
    host: String,
    _dir: tempfile::TempDir,
}

async fn env(stub: Stub, gate: LoginGate) -> Env {
    let stub = Arc::new(Mutex::new(stub));
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.mazepa.host = host.clone();
    cfg.trackers.mazepa.login.u = "stub-user".into();
    cfg.trackers.mazepa.login.p = "stub pass&=".into();
    cfg.trackers.mazepa.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), Arc::new(NoFlare));
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    ctx.skip_fixed_pauses();
    Env {
        parser: Parser::with_gate(ctx, gate),
        stub,
        host,
        _dir: dir,
    }
}

impl Env {
    fn counts(&self) -> (usize, usize) {
        let s = self.stub.lock().unwrap();
        (s.logins, s.pages)
    }

    fn page(&self) -> String {
        format!("{}/viewforum.php?f=12&start=0", self.host)
    }

    async fn parse_page(&self) -> Result<Page, CronError> {
        self.parser
            .parse_forum_page(&self.page(), Some("movie"), &self.host)
            .await
    }
}

/// Прод 2026-11-27: сессия умерла посреди обхода, все остальные страницы
/// пришли гостевыми, и никто больше не входил.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_page_is_recovered_by_re_authenticating() {
    let e = env(
        Stub {
            guest: fixture("forum_f12_guest.html"),
            authed: one_row(&fixture("forum_f12.html")),
            login_works: true,
            ..Stub::default()
        },
        LoginGate::new(TRACKER),
    )
    .await;
    let (items, _) = e
        .parse_page()
        .await
        .expect("a recoverable guest page returned an error");
    assert_eq!(items.len(), 1);
    assert_eq!(
        e.counts(),
        (1, 2),
        "one re-login, then the guest page and its retry"
    );
    assert!(
        e.parser.session_cookie().is_some(),
        "no session after the recovery"
    );

    // Форма входа — как url.Values.Encode: ключи по алфавиту, QueryEscape.
    assert_eq!(
        e.stub.lock().unwrap().login_body,
        "autologin=on&login=%D0%A3%D0%B2%D1%96%D0%B9%D1%82%D0%B8&login_password=stub+pass%26%3D&login_username=stub-user&redirect=%2Findex.php"
    );
    // Сессия лежит на диске (для следующего запуска) только именами в логе.
    let (saved, _) = e
        .parser
        .ctx
        .fetcher
        .sessions()
        .load_auth(&e.parser.domain());
    assert_eq!(saved, "bb_session=stub-session; bb_data=stub-data");
}

/// Гостевая страница никогда не должна читаться как «тут ничего нет».
#[tokio::test(flavor = "multi_thread")]
async fn an_unrecoverable_guest_page_is_an_authorization_error() {
    for login_works in [false, true] {
        let e = env(
            Stub {
                guest: fixture("forum_f12_guest.html"),
                authed: fixture("forum_f12.html"),
                login_works,
                always_guest: true,
                ..Stub::default()
            },
            LoginGate::new(TRACKER),
        )
        .await;
        let err = e.parse_page().await.expect_err("the silent zero is back");
        assert!(err.not_authorized, "{err}");
        let want = if login_works {
            format!(
                "mazepa: {} still served to a guest after a fresh login: not authorized",
                e.page()
            )
        } else {
            "mazepa: login refused (status 200, no bb_ cookie): not authorized".to_string()
        };
        assert_eq!(err.message, want);
    }
}

/// Отвергнутый вход не повторяется на каждой странице; удачный паузы не оставляет.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_login_is_held_off_but_a_successful_one_is_not() {
    let window = Duration::from_secs(1);
    let e = env(
        Stub {
            guest: fixture("forum_f12_guest.html"),
            authed: fixture("forum_f12.html"),
            always_guest: true,
            ..Stub::default()
        },
        LoginGate::with_windows(TRACKER, window, GUEST_RECOVERY_INTERVAL),
    )
    .await;
    for i in 0..5 {
        let err = e
            .parse_page()
            .await
            .expect_err("guest page returned no error");
        assert!(err.not_authorized, "attempt {i}: {err}");
        if i > 0 {
            assert!(err.message.contains("login retry held off for"), "{err}");
        }
    }
    assert_eq!(e.counts().0, 1, "the cooldown is not holding");

    tokio::time::sleep(window + Duration::from_millis(100)).await;
    e.stub.lock().unwrap().login_works = true;
    e.parser.ensure_login().await.expect("login");
    e.parser.invalidate_cookie();
    e.parser
        .ensure_login()
        .await
        .expect("a login right after a successful one was held off");
    assert_eq!(e.counts().0, 3);
}

/// Обход останавливается на отказе авторизации и не засчитывает страницы.
/// Прогонов — сколько бюджет неудач страницы: за один прогон разницу между
/// «запрос не удался» и «страница пройдена» не увидеть.
#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_stops_instead_of_settling_unauthorized_pages() {
    let e = env(
        Stub {
            guest: fixture("forum_f12_guest.html"),
            authed: fixture("forum_f12.html"),
            login_works: true,
            always_guest: true,
            ..Stub::default()
        },
        LoginGate::new(TRACKER),
    )
    .await;
    let never = |page| Task {
        update_time: NEVER.into(),
        ..Task::new(page)
    };
    e.parser
        .lock_tasks()
        .insert("12".into(), vec![never(0), never(1), never(2)]);

    for run in 0..FAIL_BUDGET {
        let err = e
            .parser
            .parse_all_task(true)
            .await
            .expect_err("parsealltask reported success over a sweep that read nothing");
        assert!(err.not_authorized, "run {run}: {err}");
    }
    let pages = e.counts().1 as i64;
    assert!(
        pages <= 2 * FAIL_BUDGET,
        "fetched {pages} pages after losing the session"
    );

    let tasks = e.parser.lock_tasks().clone();
    for t in &tasks["12"] {
        assert!(
            !t.updated_today(),
            "page {} was marked done although never read",
            t.page
        );
    }
    let data = e.parser.ctx.data_dir.clone();
    let c = cycle::load_cycle(&cycle::cycle_path(&data, TRACKER)).expect("no cycle checkpoint");
    assert_eq!(cycle::count_pending(&mut e.parser.lock_tasks(), &c), 3);
}

/// Вход не собирается заново в каждой операции: четыре копии проверки — это
/// то, из-за чего обход час шёл без сессии.
#[test]
fn every_entrypoint_logs_in_through_one_helper() {
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/mazepa.rs"))
        .unwrap();
    assert_eq!(
        src.matches("self.take_login(").count(),
        1,
        "a second login path"
    );
    for decl in [
        "pub async fn parse(",
        "pub async fn parse_all_task(",
        "pub async fn parse_latest(",
        "pub async fn update_tasks_parse(",
    ] {
        let rest = &src[src.find(decl).unwrap_or_else(|| panic!("{decl}")) + decl.len()..];
        let end = ["\n    pub ", "\n    fn ", "\n    async fn ", "\n}\n"]
            .iter()
            .filter_map(|m| rest.find(m))
            .min()
            .unwrap();
        assert!(
            rest[..end].contains("self.ensure_login()"),
            "{decl} does not authorize through ensure_login"
        );
    }
}
