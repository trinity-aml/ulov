//! Перенос `cron/selezen/selezen_test.go` и `relogin_test.go`, крайние случаи
//! разбора (сверены с Go-шными функциями) и вход против локального сервера.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/selezen")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("selezen must not need the browser here");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn parser(host: &str, user: &str, cookie: &str) -> (tempfile::TempDir, Parser) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.selezen;
    ts.host = host.into();
    ts.parse_delay = 0;
    ts.cookie = cookie.into();
    ts.login.u = user.into();
    ts.login.p = if user.is_empty() { "" } else { "p&w ё" }.into();
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), Arc::new(NoFlare));
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    (dir, Parser::new(ctx))
}

// ------------------------------------------------------------- перенос Go

/// Гостевая страница — полный каталог: ни `dle_root`, ни строки участника от
/// гостя не отличают, отличает имя в шапке.
#[test]
fn guest_page_is_detected() {
    let guest = fixture("relizy_guest.html");
    assert!(guest.contains(CATALOG_MARKER));
    assert!(!parse_page_html(&guest, GoTime::now()).is_empty());
    let (_dir, p) = parser("", "someuser", "");
    assert!(p.logged_out(&guest));
}

#[test]
fn authorized_page_is_not_flagged() {
    let authed = fixture("relizy_guest.html") + r#"<span class="user">someuser</span>"#;
    let (_dir, p) = parser("", "someuser", "");
    assert!(!p.logged_out(&authed));
    // Без логина (только кука) гостя не видно никогда.
    let (_dir, p) = parser("", "", "PHPSESSID=abc");
    assert!(!p.logged_out(&fixture("relizy_guest.html")));
}

#[tokio::test]
async fn authorize_refuses_without_credentials() {
    let (_dir, p) = parser("http://127.0.0.1:9", "", "");
    assert!(!p.login_configured());
    let e = p.authorize().await.unwrap_err();
    assert_eq!(
        e.message,
        "selezen: no cookie and no login credentials configured: not authorized"
    );
    assert!(e.not_authorized);
    // Логин без пароля — тоже не настроено.
    let (_dir, p) = parser("http://127.0.0.1:9", "u", "");
    let mut cfg = (*p.ctx.config()).clone();
    cfg.trackers.selezen.login.p.clear();
    p.ctx.set_config(cfg);
    assert!(!p.login_configured());
}

#[test]
fn a_configured_cookie_counts_as_login() {
    let (_dir, p) = parser("", "", "PHPSESSID=abc");
    assert!(p.login_configured());
}

/// `dle_root` — улика, что пейджер прочитан с каталога.
#[test]
fn catalog_carries_the_prune_guard_marker() {
    assert!(fixture("relizy_guest.html").contains(CATALOG_MARKER));
    for not_a_listing in [
        "",
        "<html><body>503</body></html>",
        "<!DOCTYPE html><html><head><title>Just a moment",
    ] {
        assert!(!not_a_listing.contains(CATALOG_MARKER));
    }
}

// ------------------------------------------------------------- разбор

/// Номер, сиды, личи, размер, тип, дата, год, имя и оригинал.
type Row<'a> = (
    &'a str,
    i64,
    i64,
    &'a str,
    &'a str,
    &'a str,
    i64,
    &'a str,
    &'a str,
);

/// Снимок разобран, как его разбирает Go-шный `parsePageHTML`.
#[test]
fn parse_page_html_reads_the_capture() {
    let rows = parse_page_html(&fixture("relizy_guest.html"), GoTime::now());
    #[rustfmt::skip]
    let want: [Row; 10] = [
        ("12965", 8, 137, "3.7 Gb", "movie", "2026-08-28T08:08:00Z", 2026, "Давление", "Pressure"),
        ("12962", 190, 247, "2.01 Gb", "movie", "2026-08-27T23:08:00Z", 2025, "Фальшивомонетчик", "L'affaire Bojarski"),
        ("12961", 67, 53, "5.18 Gb", "serial", "2026-08-27T21:08:00Z", 2026, "Следствие ведут овечки", "The Sheep Detectives"),
        ("12959", 211, 151, "5.96 Gb", "movie", "2026-08-27T14:08:00Z", 2026, "Закулисье реальности", "Backrooms"),
        ("12957", 2446, 848, "1.84 Gb", "movie", "2026-08-26T22:08:00Z", 2025, "Мотор Сити", "Motor City"),
        ("12956", 32, 18, "1.39 Gb", "serial", "2026-08-26T19:08:00Z", 2026, "Тед Лассо", "Ted Lasso [04x01-02 из 10]"),
        ("12954", 115, 98, "1.85 Gb", "serial", "2026-08-26T16:08:00Z", 2026, "Молодой Вашингтон", "Young Washington"),
        ("12953", 196, 112, "1.49 Gb", "serial", "2026-08-26T13:08:00Z", 2026, "Гейл Дотри и голливудский секс-абонемент", "Gail Daughtry and the Celebrity Sex Pass"),
        ("12951", 173, 186, "1.68 Gb", "movie", "2026-08-25T19:08:00Z", 2026, "Зловещие мертвецы: Пекло", "Evil Dead Burn"),
        ("12950", 263, 112, "1.16 Gb", "movie", "2026-08-25T15:08:00Z", 2026, "Её личный ад", "Her Private Hell"),
    ];
    assert_eq!(rows.len(), want.len());
    for (row, (id, sid, pir, size, typ, created, year, name, orig)) in rows.iter().zip(want) {
        let url = row["url"].as_str().unwrap();
        assert_eq!(item_id(url), id);
        assert!(url.starts_with("https://selezen.top/relizy-ot-selezen/"));
        assert_eq!(row["sid"], sid, "{id}");
        assert_eq!(row["pir"], pir, "{id}");
        assert_eq!(row["sizeName"], size, "{id}");
        assert_eq!(row["types"], json!([typ]), "{id}");
        assert_eq!(row["createTime"], created, "{id}");
        assert_eq!(row["relased"], year, "{id}");
        assert_eq!(row["name"], name, "{id}");
        assert_eq!(row["originalname"], orig, "{id}");
        assert_eq!(row["trackerName"], "selezen");
        assert!(row.get("magnet").is_none());
    }
    assert_eq!(
        rows[1]["title"],
        "Фальшивомонетчик / L'affaire Bojarski (2025) WEB-DLRip-AVC от DoMiNo & селезень | D"
    );
    assert_eq!(rows[1]["_so"], "laffairebojarski");
}

/// Даты, которые пропускает шаблон списка (`DD.MM.YYYY HH:MM`); ответы — от
/// `time.ParseInLocation`.
#[test]
fn create_times() {
    let cases = [
        ("27.08.2026 23:08", Some("2026-08-27T23:08:00Z")),
        ("31.02.2026 10:00", None),
        ("29.02.2024 10:00", Some("2024-02-29T10:00:00Z")),
        ("29.02.2025 10:00", None),
        // Нулевое время — тоже отказ (`IsZero`).
        ("01.01.0001 00:00", None),
        ("01.01.0001 00:01", Some("0001-01-01T00:01:00Z")),
        ("00.01.2026 10:00", None),
        ("01.00.2026 10:00", None),
        ("01.13.2026 10:00", None),
        ("01.01.2026 24:00", None),
        ("01.01.2026 23:60", None),
        ("01.01.0000 00:00", Some("0000-01-01T00:00:00Z")),
        ("", None),
    ];
    for (s, want) in cases {
        let got = parse_create_time(s).map(gotime::format_rfc3339_nano);
        assert_eq!(got.as_deref(), want, "{s:?}");
    }
}

#[test]
fn names() {
    #[rustfmt::skip]
    let cases: [(&str, &str, &str, i64, &str); 14] = [
        ("Давление / Pressure (2026) BDRip", "Давление", "Pressure", 2026, "Давление"),
        ("Имя / Second / Original (2020) WEB", "Имя", "Original", 2020, "Имя"),
        ("Имя / Second / Original (20201)", "", "", 0, "Имя"),
        ("Имя (Name) / Original (2020)", "", "", 0, "Имя"),
        ("Имя / Original(2020)", "", "", 0, "Имя"),
        ("Имя/Original (2020)", "", "", 0, "Имя"),
        ("  Имя  /  Original  (2020)", "Имя", "Original", 2020, "Имя"),
        ("Имя / Ori/ginal (2020)", "", "", 0, "Имя"),
        ("Просто имя [S01]", "", "", 0, "Просто имя"),
        ("[Group] Имя / Original (2020)", "[Group] Имя", "Original", 2020, ""),
        ("Имя | Труба", "", "", 0, "Имя"),
        ("", "", "", 0, ""),
        ("Имя / Оригинал / Третье / Четвёртое (2019)", "", "", 0, "Имя"),
        ("Имя / Original (0000)", "Имя", "Original", 0, "Имя"),
    ];
    for (title, name, orig, year, fallback) in cases {
        assert_eq!(
            parse_names(title),
            (name.to_string(), orig.to_string(), year),
            "{title:?}"
        );
        assert_eq!(fallback_name(title), fallback, "{title:?}");
    }
}

#[test]
fn types() {
    let cases = [
        ("x", "Сериал [S01] / Serial (2020)", "u.html", "serial"),
        ("x", "Сериал [1x05] / Serial (2020)", "u.html", "serial"),
        ("x", "Сериал [1х05] / Serial (2020)", "u.html", "serial"),
        ("x", "Сериал [1X05] / Serial (2020)", "u.html", "movie"),
        ("x", "Сериал [s01] / Serial (2020)", "u.html", "movie"),
        ("x", "Фильм TVShows", "u.html", "serial"),
        ("x", "Фильм", "u-TVSHOWS.html", "serial"),
        (">Мульт</a>", "Сериал [S01]", "u.html", "multfilm"),
        (">мультфильм", "Фильм", "u.html", "multfilm"),
        (">МУЛЬТ", "Фильм", "u.html", "movie"),
    ];
    for (row, title, url, want) in cases {
        assert_eq!(
            types_for_row(row, title, url),
            [want.to_string()],
            "{title:?}"
        );
    }
}

#[test]
fn item_ids() {
    let cases = [
        ("https://h/relizy-ot-selezen/12962-x.html", "12962"),
        ("https://h/relizy-ot-selezen/x-12962.html", ""),
        ("https://h/relizy-ot-selezen/012962-x.html", "012962"),
        ("https://h/other/12962-x.html", ""),
    ];
    for (url, want) in cases {
        assert_eq!(item_id(url), want, "{url}");
    }
}

#[test]
fn pager() {
    assert_eq!(max_page(&fixture("relizy_guest.html")), 1004);
    assert_eq!(max_page(""), 1);
    assert_eq!(
        max_page("/relizy-ot-selezen/page/99999999999999999999/ /relizy-ot-selezen/page/7/"),
        7
    );
    assert_eq!(max_page("/relizy-ot-selezen/page/0/"), 1);
}

#[test]
fn counter_overflow_is_max_int() {
    let page = fixture("relizy_guest.html").replacen(
        r#"<i class="bx bx-chevrons-up"></i> 8 "#,
        r#"<i class="bx bx-chevrons-up"></i> 99999999999999999999 "#,
        1,
    );
    let rows = parse_page_html(&page, GoTime::now());
    assert_eq!(rows[0]["sid"], i64::MAX);
}

// ------------------------------------------------------------- вход

#[derive(Default)]
struct Site {
    /// Ответ на вход: "ok", "late" (сначала пустой `PHPSESSID`), иначе отказ.
    login: &'static str,
    log: Vec<String>,
    headers: Vec<HeaderMap>,
}

type Shared = Arc<Mutex<Site>>;

async fn served(login: &'static str) -> (String, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Site {
        login,
        ..Site::default()
    }));
    let s = shared.clone();
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
            let shared = s.clone();
            async move {
                let mut s = shared.lock().unwrap();
                let cookie = headers
                    .get(header::COOKIE)
                    .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                    .unwrap_or_default();
                s.log.push(format!(
                    "{method} {} cookie={cookie} body={}",
                    uri.path(),
                    String::from_utf8_lossy(&body)
                ));
                s.headers.push(headers);
                if method == Method::POST {
                    let mut h = HeaderMap::new();
                    let mut add = |v: &str| h.append(header::SET_COOKIE, v.parse().unwrap());
                    match s.login {
                        "ok" => {
                            add("dle_user_id=7; path=/");
                            add("PHPSESSID=s1; path=/; HttpOnly");
                        }
                        "late" => {
                            add("PHPSESSID= ; path=/");
                            add("PHPSESSID=s2");
                        }
                        _ => {
                            add("dle_newpm=0; path=/");
                            add("dle_password=; expires=Thu, 01 Jan 1970 00:00:01 GMT");
                        }
                    }
                    return (StatusCode::FOUND, h, "").into_response();
                }
                let resp: Response = (
                    StatusCode::OK,
                    "<html><body id=\"dle_root\">guest</body></html>",
                )
                    .into_response();
                resp
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), shared)
}

#[tokio::test]
async fn login_form_and_session_cookie() {
    let (host, shared) = served("ok").await;
    let (_dir, p) = parser(&format!("{host}/"), "u", "");
    assert_eq!(p.take_login().await.unwrap(), "PHPSESSID=s1; _ym_isad=2;");
    let s = shared.lock().unwrap();
    assert_eq!(
        s.log,
        [
            "POST / cookie= body=login=submit&login_name=u&login_not_save=1&login_password=p%26w+%D1%91"
        ]
    );
    let h = &s.headers[0];
    let get = |n: &str| h.get(n).map(|v| v.to_str().unwrap().to_string());
    assert_eq!(get("user-agent").as_deref(), Some(SELEZEN_UA));
    assert_eq!(get("accept").as_deref(), Some(LOGIN_ACCEPT));
    assert_eq!(get("accept-language").as_deref(), Some("en-US,en;q=0.9"));
    assert_eq!(get("referer"), Some(format!("{host}/")));
    assert_eq!(get("origin"), Some(host.clone()));
    assert_eq!(
        get("content-type").as_deref(),
        Some("application/x-www-form-urlencoded")
    );
}

#[tokio::test]
async fn login_takes_the_first_non_blank_session() {
    let (host, _) = served("late").await;
    let (_dir, p) = parser(&host, "u", "");
    assert_eq!(p.take_login().await.unwrap(), "PHPSESSID=s2; _ym_isad=2;");
}

#[tokio::test]
async fn login_failures() {
    let (host, _) = served("reject").await;
    let (_dir, p) = parser(&host, "u", "");
    let e = p.take_login().await.unwrap_err();
    assert_eq!(
        e.message,
        "selezen: login POST returned 302 without a session cookie; set: [dle_newpm dle_password]"
    );
    assert!(!e.not_authorized);

    let (_dir, p) = parser("  ", "u", "");
    assert_eq!(
        p.take_login().await.unwrap_err().message,
        "selezen: host is not configured"
    );
}

/// Пауза — после любой попытки; сброс сессии её снимает.
#[tokio::test]
async fn login_cooldown() {
    let (host, shared) = served("reject").await;
    let (_dir, p) = parser(&host, "u", "");
    assert!(p.ensure_cookie().await.is_err());
    let e = p.ensure_cookie().await.unwrap_err();
    assert!(
        e.message == "selezen: login cooldown, retry in 2m0s"
            || e.message == "selezen: login cooldown, retry in 1m59s",
        "{}",
        e.message
    );
    assert!(!e.not_authorized);
    assert_eq!(shared.lock().unwrap().log.len(), 1);
    p.invalidate_cookie();
    shared.lock().unwrap().login = "ok";
    assert_eq!(
        p.ensure_cookie().await.unwrap(),
        "PHPSESSID=s1; _ym_isad=2;"
    );
    // Живая кука — без входа, и она сохранена.
    assert_eq!(
        p.ensure_cookie().await.unwrap(),
        "PHPSESSID=s1; _ym_isad=2;"
    );
    assert_eq!(shared.lock().unwrap().log.len(), 2);
    assert_eq!(
        p.ctx.fetcher.sessions().load_auth("127.0.0.1").0,
        "PHPSESSID=s1; _ym_isad=2;"
    );
}

/// Кука из конфига отключает вход: гостевая страница с ней — сразу отказ
/// авторизации, а не пустая страница.
#[tokio::test]
async fn the_give_up_path_is_an_authorization_failure() {
    let (host, shared) = served("ok").await;
    let (_dir, p) = parser(&host, "stub-user", "stub=cookie");
    let e = p
        .fetch_listing(&format!("{host}/relizy-ot-selezen/"), 1)
        .await
        .unwrap_err();
    assert_eq!(
        e.message,
        "selezen: page 1 is still missing the account marker after a fresh login: not authorized"
    );
    assert!(e.not_authorized);
    assert_eq!(shared.lock().unwrap().log.len(), 1);
}

#[tokio::test]
async fn parse_flags() {
    let (_dir, p) = parser("", "", "");
    p.busy.store(true, Ordering::SeqCst);
    assert_eq!(p.parse(0, 0).await.unwrap().status, "work");
    assert_eq!(p.parse_all_task(false).await.unwrap(), "work");
    p.busy.store(false, Ordering::SeqCst);
    // Хоста нет — «conf», без входа.
    assert_eq!(p.parse(0, 0).await.unwrap().status, "conf");
    p.latest.store(true, Ordering::SeqCst);
    assert_eq!(p.parse_latest(1).await.unwrap(), "work");
    p.latest.store(false, Ordering::SeqCst);
    let mut cfg = (*p.ctx.config()).clone();
    cfg.disable_trackers = vec![" Selezen ".into()];
    p.ctx.set_config(cfg);
    assert_eq!(p.parse(0, 0).await.unwrap().status, "disabled");
}

#[test]
fn file_time_prefers_update_time() {
    let at = |s: &str| gotime::parse_rfc3339_strict(s).unwrap();
    let rec = |v: serde_json::Value| -> Torrent { serde_json::from_value(v).unwrap() };
    let both =
        rec(json!({"updateTime": "2026-01-02T03:04:05Z", "createTime": "2025-01-01T00:00:00Z"}));
    assert_eq!(file_time(Some(&both)), at("2026-01-02T03:04:05Z"));
    // Пустое или неразборчивое `updateTime` — `createTime`.
    for update in ["", " ", "вчера"] {
        let t = rec(json!({"updateTime": update, "createTime": "2025-01-01T00:00:00+03:00"}));
        assert_eq!(
            file_time(Some(&t)),
            at("2024-12-31T21:00:00Z"),
            "{update:?}"
        );
    }
    let before = GoTime::now();
    assert!(file_time(Some(&rec(json!({})))) >= before);
    assert!(file_time(None) >= before);
}
