//! Перенос `cron/toloka/login_test.go` и проверки разбора. Там, где Go
//! проверяет исходник строками, здесь проверяется поведение: на поддельном
//! сайте, где одна и та же страница то принимает сессию, то отдаёт форму входа.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/toloka")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("toloka tests must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn ctx_in(dir: &tempfile::TempDir, host: &str, user: &str) -> Arc<Ctx> {
    let mut cfg = ulov_config::Config::defaults();
    let t = &mut cfg.trackers.toloka;
    t.host = host.into();
    t.fetch_mode = String::new();
    t.login.u = user.into();
    t.login.p = "secret".into();
    t.parse_delay = 1;
    // Сессия браузера: без неё вход позвал бы браузер.
    let cookies = dir.path().join("cookie");
    std::fs::create_dir_all(&cookies).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let domain = domain_from_host(host);
    std::fs::write(
        cookies.join(format!("{domain}.json")),
        serde_json::json!({
            "domain": domain, "flare_cookie": "cf_clearance=x",
            "flare_user_agent": "Mozilla/5.0 Test", "flare_obtained": now,
        })
        .to_string(),
    )
    .unwrap();
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), Arc::new(NoFlare));
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    ctx.skip_fixed_pauses();
    ctx
}

fn offline_parser() -> (tempfile::TempDir, Parser) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(&dir, "https://toloka.to", "user");
    (dir, Parser::new(ctx))
}

/// Поддельный toloka: вход выдаёт sid, страница раздела отвечает по очереди
/// из `script` («list» — пустой раздел, «login» — форма входа, «maint» —
/// страница не на украинском; кончился — «list»).
#[derive(Default)]
struct Stub {
    logins: usize,
    pages: usize,
    script: Vec<&'static str>,
    sent: Vec<String>,
}

type Shared = Arc<Mutex<Stub>>;

async fn serve(stub: Shared) -> String {
    async fn handle(
        State(stub): State<Shared>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
    ) -> Response {
        let mut s = stub.lock().unwrap();
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut h = HeaderMap::new();
        if uri.path() == "/login.php" && method == Method::POST {
            s.logins += 1;
            for c in [
                format!("toloka_sid=L{}; path=/", s.logins),
                "toloka_data=a%3A1%3A%7Bs%3A6%3A%22userid%22%3Bi%3A7%3B%7D; path=/".into(),
            ] {
                h.append(header::SET_COOKIE, c.parse().unwrap());
            }
            return (StatusCode::FOUND, h).into_response();
        }
        s.pages += 1;
        s.sent.push(cookie);
        let n = s.pages;
        h.append(
            header::SET_COOKIE,
            format!("toloka_sid=P{n}; path=/").parse().unwrap(),
        );
        h.insert(
            header::CONTENT_TYPE,
            "text/html; charset=UTF-8".parse().unwrap(),
        );
        let body = if s.script.is_empty() {
            "list"
        } else {
            s.script.remove(0)
        };
        let body = match body {
            "login" => fixture("login_form.html"),
            "maint" => {
                "<html><head><title>Toloka</title></head><body>Технічні роботи</body></html>".into()
            }
            _ => r#"<html lang="uk"><body><table class="forumline"></table></body></html>"#.into(),
        };
        (StatusCode::OK, h, body).into_response()
    }
    let app = axum::Router::new().fallback(handle).with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn online_parser(script: Vec<&'static str>) -> (tempfile::TempDir, Parser, Shared) {
    let stub: Shared = Arc::new(Mutex::new(Stub {
        script,
        ..Stub::default()
    }));
    let host = serve(stub.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(&dir, &host, "user");
    (dir, Parser::new(ctx), stub)
}

#[test]
fn login_form_is_recognised_on_the_live_page() {
    assert!(looks_like_login_form(&fixture("login_form.html")));
    // С двух сторон: обычный список за форму входа приниматься не должен.
    let listing = r#"<html lang="uk"><body><table class="forumline"><a href="viewtopic.php?t=1">Тема</a></table></body></html>"#;
    assert!(!looks_like_login_form(listing));
}

#[test]
fn parser_invents_no_user_agent() {
    // UA задаёт Fetcher или браузер: свой UA рядом с ClientHello Chrome выдаёт
    // клиента.
    let src = include_str!("toloka.rs");
    assert!(!src.contains(concat!("\"Mozilla", "/5.0")));
}

#[test]
fn relogin_threshold_is_bounded() {
    // Одна форма входа — не довод, что сессия мертва; но и ждать долго нельзя.
    const _: () = assert!(SESSION_REFUSALS_BEFORE_RELOGIN >= 2);
    const _: () = assert!(SESSION_REFUSALS_BEFORE_RELOGIN <= 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_refusal_keeps_the_session() {
    let (_d, p, stub) = online_parser(vec!["login", "list", "login", "login", "list"]).await;
    let err = p.parse_page("16", 0).await.unwrap_err();
    assert!(!err.not_authorized, "{err}");
    assert_eq!(err.message, "toloka: cat=16 page=0 served the login form");
    assert!(!p.cookie().is_empty());
    // Хорошая страница обнуляет счётчик: следующие два отказа — ещё не три подряд.
    assert!(p.parse_page("16", 0).await.unwrap().is_empty());
    for _ in 0..2 {
        let err = p.parse_page("16", 0).await.unwrap_err();
        assert!(!err.not_authorized, "{err}");
    }
    assert!(p.parse_page("16", 0).await.is_ok());
    assert!(!p.cookie().is_empty());
    assert_eq!(stub.lock().unwrap().logins, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn three_refusals_in_a_row_drop_the_session() {
    let (_d, p, stub) = online_parser(vec!["login"; 4]).await;
    for _ in 0..2 {
        assert!(!p.parse_page("16", 0).await.unwrap_err().not_authorized);
    }
    let err = p.parse_page("16", 0).await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert!(p.cookie().is_empty());
    assert!(p.ctx.fetcher.sessions().load_auth(&p.domain()).0.is_empty());
    // Сброс сессии не снимает паузу входа: следующая страница не входит заново.
    let err = p.parse_page("16", 0).await.unwrap_err();
    assert!(
        err.message.starts_with("toloka: login on cooldown for "),
        "{err}"
    );
    let s = stub.lock().unwrap();
    assert_eq!((s.logins, s.pages), (1, 3));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_is_not_a_listing_does_not_reset_the_refusals() {
    // Страница техработ — не довод, что сессия жива: отказы до и после неё
    // идут подряд.
    let (_d, p, _stub) = online_parser(vec!["login", "login", "maint", "login"]).await;
    for _ in 0..2 {
        assert!(!p.parse_page("16", 0).await.unwrap_err().not_authorized);
    }
    assert!(p.parse_page("16", 0).await.unwrap().is_empty());
    assert!(p.parse_page("16", 0).await.unwrap_err().not_authorized);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_password_is_not_sent() {
    let stub: Shared = Arc::new(Mutex::new(Stub::default()));
    let host = serve(stub.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_in(&dir, &host, "user");
    let mut cfg = (*ctx.config()).clone();
    cfg.trackers.toloka.login.p = "  ".into();
    ctx.set_config(cfg);
    let p = Parser::new(ctx);
    let err = p.ensure_cookie().await.unwrap_err();
    assert_eq!(
        err.message,
        "toloka: login credentials missing: not authorized"
    );
    assert_eq!(stub.lock().unwrap().logins, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn parse_latest_defaults_to_five_pages() {
    let (_d, p, stub) = online_parser(vec![]).await;
    p.lock_tasks()
        .insert("16".into(), (0..8).map(Task::new).collect());
    assert_eq!(p.parse_latest(0).await.unwrap(), "ok");
    assert_eq!(stub.lock().unwrap().pages, 5);
}

#[tokio::test]
async fn a_disabled_tracker_is_not_crawled() {
    let (_d, p) = offline_parser();
    let mut cfg = (*p.ctx.config()).clone();
    cfg.disable_trackers = vec!["Toloka".into()];
    p.ctx.set_config(cfg);
    let res = p.parse(0).await.unwrap();
    assert_eq!(res.status, "disabled");
    assert_eq!(res.by_category, None);
}

#[tokio::test]
async fn invalidate_keeps_the_login_cooldown() {
    let (_d, p) = offline_parser();
    {
        let mut s = p.lock_session();
        s.cookie = "toloka_sid=x; toloka_ssl=1; toloka_data=y;".into();
        s.last_login_attempt = Some(Instant::now());
    }
    p.invalidate_cookie();
    assert!(p.cookie().is_empty());
    assert!(p.lock_session().last_login_attempt.is_some());
    let err = p.ensure_cookie().await.unwrap_err();
    assert!(err.not_authorized, "{err}");
    assert_eq!(
        err.message,
        "toloka: login on cooldown for 5m0s: not authorized"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successful_login_still_counts_as_an_attempt() {
    // Отметка попытки не обнуляется и при успехе: иначе каждый отказ страницы
    // покупал бы новый вход.
    let (_d, p, stub) = online_parser(vec![]).await;
    assert_eq!(
        p.ensure_cookie().await.unwrap(),
        "toloka_sid=L1; toloka_ssl=1; toloka_data=a%3A1%3A%7Bs%3A6%3A%22userid%22%3Bi%3A7%3B%7D;"
    );
    // Сессия на диске сразу после входа, а не с первой страницей: та может
    // упасть без Set-Cookie.
    assert_eq!(
        p.ctx.fetcher.sessions().load_auth(&p.domain()).0,
        p.cookie()
    );
    p.invalidate_cookie();
    assert!(p.ensure_cookie().await.unwrap_err().not_authorized);
    assert_eq!(stub.lock().unwrap().logins, 1);
}

#[tokio::test]
async fn cooldown_counts_down() {
    let (_d, p) = offline_parser();
    p.lock_session().last_login_attempt = Instant::now().checked_sub(Duration::from_secs(61));
    let err = p.ensure_cookie().await.unwrap_err();
    assert_eq!(
        err.message,
        "toloka: login on cooldown for 3m59s: not authorized"
    );
}

#[tokio::test]
async fn parse_and_parse_all_task_share_one_flag() {
    let (_d, p) = offline_parser();
    {
        let _busy = RunFlag::try_take(&p.busy).unwrap();
        assert_eq!(p.parse(0).await.unwrap().status, "work");
        assert_eq!(p.parse_all_task(false).await.unwrap(), "work");
    }
    let _busy = RunFlag::try_take(&p.busy).unwrap();
    assert_eq!(p.parse(0).await.unwrap().status, "work");
}

#[tokio::test(flavor = "multi_thread")]
async fn sweeps_stop_on_an_authorization_error() {
    // Пауза входа: каждая страница отказала бы так же, и обход не идёт дальше.
    let (_d, p, stub) = online_parser(vec![]).await;
    p.lock_session().last_login_attempt = Some(Instant::now());
    {
        let mut tasks = p.lock_tasks();
        for cat in ["16", "32"] {
            tasks.insert(cat.into(), (0..3).map(Task::new).collect());
        }
    }
    for err in [
        p.parse_all_task(true).await.unwrap_err(),
        p.parse_latest(3).await.unwrap_err(),
    ] {
        assert!(err.not_authorized, "{err}");
    }
    assert_eq!(stub.lock().unwrap().pages, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn rotated_sid_reaches_the_next_request() {
    // Ответ страницы меняет sid; следующий запрос должен уйти уже с ним.
    let (_d, p, stub) = online_parser(vec![]).await;
    p.parse_page("16", 0).await.unwrap();
    p.parse_page("16", 1).await.unwrap();
    let sent = stub.lock().unwrap().sent.clone();
    assert!(sent[0].contains("toloka_sid=L1"), "{}", sent[0]);
    assert!(sent[1].contains("toloka_sid=P1"), "{}", sent[1]);
    assert!(!sent[1].contains("toloka_sid=L1"), "{}", sent[1]);
    assert!(p.cookie().contains("toloka_sid=P2"));
    assert!(
        p.ctx
            .fetcher
            .sessions()
            .load_auth(&p.domain())
            .0
            .contains("toloka_sid=P2")
    );
}

#[test]
fn set_cookie_is_carried_forward() {
    let (_d, p) = offline_parser();
    p.lock_session().cookie = "toloka_sid=OLD; toloka_ssl=1; toloka_data=DATA;".into();
    let current = p.cookie();
    let got = p.apply_set_cookie(
        &[
            "toloka_sid=NEW; path=/; secure; httponly".into(),
            "toloka___tt=123; path=/".into(),
        ],
        &current,
    );
    assert!(got.contains("toloka_sid=NEW"), "{got}");
    assert!(!got.contains("toloka_sid=OLD"), "{got}");
    assert!(got.contains("toloka_data=DATA"), "{got}");
    assert!(got.contains("toloka___tt=123"), "{got}");
    // Своя копия парсера тоже сдвигается, иначе следующий прогон начнёт с
    // мёртвой сессии.
    assert_eq!(p.cookie(), got);
    assert_eq!(p.ctx.fetcher.sessions().load_auth("toloka.to").0, got);
}

#[test]
fn set_cookie_without_a_session_does_not_create_one() {
    // Как в Go: кука парсера меняется, только если она есть.
    let (_d, p) = offline_parser();
    let got = p.apply_set_cookie(&["toloka_sid=G1; path=/".into()], "");
    assert_eq!(got, "toloka_sid=G1");
    assert!(p.cookie().is_empty());
}

#[test]
fn deletion_does_not_wipe_a_live_cookie() {
    let (_d, p) = offline_parser();
    p.lock_session().cookie = "toloka_sid=LIVE; toloka_data=DATA;".into();
    let current = p.cookie();
    let got = p.apply_set_cookie(
        &["toloka_sid=; expires=Thu, 01-Jan-1970 00:00:00 GMT; path=/".into()],
        &current,
    );
    assert!(got.contains("toloka_sid=LIVE"), "{got}");
}

#[test]
fn no_set_cookie_leaves_the_session_alone() {
    let (_d, p) = offline_parser();
    p.lock_session().cookie = "toloka_sid=LIVE; toloka_data=DATA;".into();
    let current = p.cookie();
    assert_eq!(p.apply_set_cookie(&[], &current), current);
}

#[test]
fn login_form_is_encoded_like_url_values() {
    assert_eq!(
        encode_login_form("stub-user", "stub pass&="),
        "autologin=on&login=%D0%92%D1%85%D1%96%D0%B4&password=stub+pass%26%3D&redirect=index.php%3F&ssl=on&username=stub-user"
    );
}

#[test]
fn sid_fingerprint_hides_the_value() {
    assert_eq!(sid_fingerprint("toloka_data=x"), "none");
    assert_eq!(sid_fingerprint("toloka_sid=; toloka_data=x"), "none");
    let fp = sid_fingerprint("toloka_sid=abc; toloka_data=x");
    assert_eq!(fp, "ba7816"); // первые три байта sha256("abc")
    assert_eq!(fp, sid_fingerprint("toloka_ssl=1; toloka_sid=abc"));
}

#[test]
fn list_time_is_utc_and_rejects_impossible_dates() {
    // Дефисы даты вызывающий код уже заменил точками, как в Go.
    let t = |s: &str| parse_list_time(s).map(gotime::format_rfc3339_nano);
    assert_eq!(
        t("2026.12.18 21:47").as_deref(),
        Some("2026-12-18T21:47:00Z")
    );
    assert_eq!(
        t("2024.02.29 23:59").as_deref(),
        Some("2024-02-29T23:59:00Z")
    );
    assert_eq!(t("2026.02.30 10:00"), None);
    assert_eq!(t("2025.02.29 10:00"), None);
    assert_eq!(t("2026.12.18 24:00"), None);
    assert_eq!(t("2026.12.18 23:60"), None);
    assert_eq!(t("2026.13.01 10:00"), None);
    assert_eq!(t("0001.01.01 00:00"), None);
    assert_eq!(t("2026.12.18"), None);
    assert_eq!(t("2026-12-18 21:47"), None);
    assert_eq!(
        t("0000.06.15 12:00").as_deref(),
        Some("0000-06-15T12:00:00Z")
    );
}

#[test]
fn counters_saturate_like_atoi() {
    assert_eq!(atoi(""), 0);
    assert_eq!(atoi("0042"), 42);
    assert_eq!(atoi("99999999999999999999999"), i64::MAX);
}

#[test]
fn fallback_name_cuts_at_the_first_separator() {
    assert_eq!(fallback_name("Збірка [WEB-DL]"), "Збірка");
    assert_eq!(fallback_name("Концерт | Live"), "Концерт");
    assert_eq!(fallback_name("[Збірка] Фільми"), "");
    assert_eq!(fallback_name("Просто назва"), "Просто назва");
}

/// Строка списка в разметке toloka (2026-12-19); `{sid}` — хвост ссылок.
fn live_row(sid_topic: &str, sid_download: &str) -> String {
    format!(
        "<table><tr><th>Тема</th></tr>\n<tr>\n\t\t<td class=\"row1\" width=\"100%\"><span class=\"topictitle\"><a href=\"t677407{sid_topic}\" class=\"topictitle\">Ґрейс (Сезони 1-6) / Grace (Seasons 1-6) (2021-2026) WEB-DLRip-AVC Ukr/Eng</a></span></td>\n\t\t<td class=\"row2\"><span class=\"seedmed\" title=\"Роздають\"><b>4</b></span><span class=\"genmed\"> | </span><span class=\"leechmed\" title=\"Завантажують\"><b>8</b></span></td>\n\t\t<td class=\"row2\"><div class=\"gensmall\"><a href=\"download.php?id=694645{sid_download}\" rel=\"nofollow\" style=\"text-decoration: none\">16.13&nbsp;GB</a></div></td>\n\t\t<td class=\"row3\"><span class=\"postdetails\">2026-12-18 16:39</span></td>\n</tr>\n</table>"
    )
}

#[test]
fn links_with_a_session_id_are_parsed() {
    // Ответ, в котором phpBB сменил sid, дописывает его во все ссылки. У Go
    // такая страница пустая; здесь она та же, что без sid.
    let strip = |items: Vec<Item>| -> Vec<(Torrent, String)> {
        items
            .into_iter()
            .map(|mut it| {
                it.torrent.remove("updateTime");
                (it.torrent, it.download_id)
            })
            .collect()
    };
    let plain = strip(parse_page_html(
        "https://toloka.to",
        "32",
        &live_row("", ""),
    ));
    assert_eq!(plain.len(), 1);
    assert_eq!(
        as_string(plain[0].0.get("url")),
        "https://toloka.to/t677407"
    );
    assert_eq!(plain[0].1, "694645");
    let sid = "0123456789abcdef0123456789abcdef";
    for (topic, download) in [
        (format!("?sid={sid}"), format!("&amp;sid={sid}")),
        (format!("?sid={sid}"), format!("&sid={sid}")),
    ] {
        let got = strip(parse_page_html(
            "https://toloka.to",
            "32",
            &live_row(&topic, &download),
        ));
        assert_eq!(got, plain, "{topic} {download}");
    }
    // Другой хвост — не sid: строка, как и у Go, пропускается.
    assert!(parse_page_html("https://toloka.to", "32", &live_row("?view=newest", "")).is_empty());
}

#[test]
fn hd_documentaries_are_stored_with_documentary_types() {
    // Раздел 140 (документальное HD): у Go типов нет, и строка пропускается.
    // Перенос `ParseTorrentsFromPage_Cat140HdDocs_YieldsDocTypes` из C#
    // (`b43fc81`): типы документалистики, правила названий фильмов. Строка
    // C# — в разметке toloka (шаблоны Go ждут атрибутов, которых в ней нет).
    let page = "<table><tr><th>Тема</th></tr>\n<tr>\n\t\t<td class=\"row1\" width=\"100%\"><span class=\"topictitle\"><a href=\"t700099\" class=\"topictitle\">Ваяна / Moana (2026) WEB-DL</a></span></td>\n\t\t<td class=\"row2\"><span class=\"seedmed\" title=\"Роздають\"><b>29</b></span><span class=\"genmed\"> | </span><span class=\"leechmed\" title=\"Завантажують\"><b>12</b></span></td>\n\t\t<td class=\"row2\"><div class=\"gensmall\"><a href=\"download.php?id=715016\" rel=\"nofollow\" style=\"text-decoration: none\">21.39&nbsp;GB</a></div></td>\n\t\t<td class=\"row3\"><span class=\"postdetails\">2026-09-08 16:58</span></td>\n</tr>\n</table>";
    let items = parse_page_html("https://toloka.to", "140", page);
    assert_eq!(items.len(), 1);
    let t = &items[0].torrent;
    assert_eq!(t["types"], serde_json::json!(["docuserial", "documovie"]));
    assert_eq!(as_string(t.get("name")), "Ваяна");
    assert_eq!(as_string(t.get("originalname")), "Moana");
    assert_eq!(t["relased"], serde_json::json!(2026));
    assert_eq!(as_string(t.get("url")), "https://toloka.to/t700099");
    assert_eq!(items[0].download_id, "715016");
    // Название в разделе 140 — по правилам фильмов, как у раздела 12.
    let title = "Земля / Earth (Частина 1) (2026) WEB-DL";
    assert_eq!(parse_title("140", title), parse_title("12", title));
    assert_ne!(parse_title("140", title), parse_title("32", title));
    assert_eq!(types_for_category("140"), types_for_category("12"));
}
