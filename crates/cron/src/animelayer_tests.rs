//! Перенос `cron/animelayer/animelayer_test.go` и `relogin_test.go`, крайние
//! случаи разбора (сверены с Go-шными функциями) и вход против локального
//! HTTPS-сервера.

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;

#[path = "../tests/support/tls.rs"]
mod tls;

const HOST: &str = "https://animelayer.ru";

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/animelayer")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn golden_zone() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::fixed(jiff::tz::offset(3))
}

fn listing(body: &str, page: i64) -> Vec<Row> {
    parse_listing(body, HOST, page, GoTime::now(), &golden_zone())
}

static ANON_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!-- noindex -->.*?<!--/noindex-->").unwrap());

/// Страница участника из гостевой: сайт меняет только шапку, два блока
/// `<!-- noindex -->` со ссылками на вход и регистрацию.
fn authorized(body: &str) -> String {
    let out = ANON_BLOCK.replace_all(
        body,
        r#"<div class="profile-menu"><a rel="nofollow" href="/auth/logout/">Выход</a></div>"#,
    );
    assert!(
        anonymous_marker(&out).is_none(),
        "fixture still looks anonymous"
    );
    out.into_owned()
}

/// Каталог открыт: «страница пришла» гостя от участника не отличает, отличает
/// шапка.
#[test]
fn anonymous_listing_is_detected() {
    let body = fixture("listing_anime_anon.html");
    assert!(body.contains(CATALOG_MARKER));
    assert!(!listing(&body, 1).is_empty());
    assert_eq!(anonymous_marker(&body), Some("/auth/login/"));
    // Прежняя проверка искала атрибут формы, которого на списке нет.
    assert!(!body.contains(r#"action="/auth/login/""#));
}

#[test]
fn authorized_listing_is_not_flagged() {
    let body = authorized(&fixture("listing_anime_anon.html"));
    assert_eq!(anonymous_marker(&body), None);
    assert!(!listing(&body, 1).is_empty());
}

#[test]
fn parse_listing_reads_the_capture() {
    let rows = listing(&fixture("listing_anime_anon.html"), 1);
    // 36 строк; у «Black Torch» год через пробел («</strong> 2026»), шаблон
    // года его не узнаёт, и строки нет и у Go.
    assert_eq!(rows.len(), 35);
    let size = Regex::new(r"^[0-9]+(\.[0-9]+)? (KB|MB|GB|TB|КБ|МБ|ГБ|ТБ)$").unwrap();
    for r in &rows {
        assert!(
            r.url.starts_with("https://animelayer.ru/torrent/"),
            "{}",
            r.url
        );
        assert!(r.url.ends_with('/'), "{}", r.url);
        assert!(!r.title.is_empty() && !r.name.is_empty(), "{}", r.title);
        assert!(!r.create_time.is_zero(), "{}", r.title);
        assert!(r.relased > 0, "{}", r.title);
        assert!(
            size.is_match(&r.size_name),
            "{}: {:?}",
            r.title,
            r.size_name
        );
    }
    let first = &rows[0];
    assert_eq!(
        first.url,
        "https://animelayer.ru/torrent/6a4fb783a3a552508508aa82/"
    );
    assert_eq!(
        first.title,
        "Katainaka no Ossan, Kensei ni Naru II / Старик из деревни становится Святым мечом 2 (1—8) [1080p]"
    );
    assert_eq!(first.name, "Старик из деревни становится Святым мечом 2");
    assert_eq!(first.original, "Katainaka no Ossan, Kensei ni Naru II");
    assert_eq!((first.sid, first.pir, first.relased), (8, 2, 2026));
    assert_eq!(first.size_name, "5.45 GB");
    // «Обновлён: 27 августа в 22:24» — текущий год, полночь в местной зоне.
    let year = jiff::Timestamp::now()
        .to_zoned_datetime(golden_zone())
        .year();
    assert_eq!(
        gotime::format_rfc3339_nano(first.create_time),
        format!("{year}-08-26T21:00:00Z")
    );
    assert!(rows.iter().any(|r| r.title.ends_with(" [720p]")));
}

#[test]
fn looks_like_html_cases() {
    let cases: [(&[u8], bool); 8] = [
        (b"d8:announce35:http://tracker.example/announce", false),
        (b"<!DOCTYPE html>\n<html>", true),
        (b"\r\n\t  <html>", true),
        (b"", false),
        (&[b' '; 64], false),
        (b"\x0b<html>", false),
        ("\u{a0}<html>".as_bytes(), false),
        (b"   <", true),
    ];
    for (data, want) in cases {
        assert_eq!(looks_like_html(data), want, "{data:?}");
    }
    let mut late = vec![b' '; 64];
    late.push(b'<');
    assert!(!looks_like_html(&late));
    let mut edge = vec![b' '; 63];
    edge.push(b'<');
    assert!(looks_like_html(&edge));
}

/// Вход шлёт поля прямо в эту форму: переименуют поля — сессии не будет.
#[test]
fn login_form_contract() {
    let body = fixture("login_page.html");
    for want in [
        r#"action="/auth/login/""#,
        r#"name="login""#,
        r#"name="password""#,
        r#"method="post""#,
    ] {
        assert!(body.contains(want), "{want}");
    }
}

#[test]
fn russian_dates() {
    let cases = [
        ("5 марта 2024", "2024-03-04T21:00:00Z"),
        ("05 марта 2024", "2024-03-04T21:00:00Z"),
        ("5 МАРТА 2024", "2024-03-04T21:00:00Z"),
        (" 5 марта 2024 ", "2024-03-04T21:00:00Z"),
        ("5  марта  2024", "2024-03-04T21:00:00Z"),
        ("5\u{a0}марта\u{a0}2024", "2024-03-04T21:00:00Z"),
        ("05.03.2024", "2024-03-04T21:00:00Z"),
        ("5.03.2024", "2024-03-04T21:00:00Z"),
        ("29 февраля 2024", "2024-02-28T21:00:00Z"),
        ("1 января 2000", "1999-12-31T21:00:00Z"),
        ("31 декабря 1999", "1999-12-30T21:00:00Z"),
        ("5 марта 0000", "0000-03-04T21:00:00Z"),
        ("31 февраля 2024", "zero"),
        ("29 февраля 2023", "zero"),
        ("0 марта 2024", "zero"),
        ("123 марта 2024", "zero"),
        ("5 май 2024", "zero"),
        ("05.3.2024", "zero"),
        ("5 3 2024", "zero"),
        ("5 марта 24", "zero"),
        ("5 марта 20245", "zero"),
        ("5 марта2024", "zero"),
        ("5марта 2024", "zero"),
        ("05.03.2024 2026", "zero"),
    ];
    for (s, want) in cases {
        let got = parse_russian_date(s, &golden_zone())
            .map_or("zero".into(), gotime::format_rfc3339_nano);
        assert_eq!(got, want, "{s:?}");
    }
}

#[test]
fn create_time_fallbacks() {
    let zone = golden_zone();
    let now = GoTime::from_unix(1_766_000_000, 5);
    let year = jiff::Timestamp::from_second(1_766_000_000)
        .unwrap()
        .to_zoned_datetime(zone.clone())
        .year();
    let full = r#"<span class="gray">Добавлен:</span>5 марта 2024"#;
    let short = r#"<span class="gray">Обновлён:</span>27 августа в22:24"#;
    assert_eq!(
        gotime::format_rfc3339_nano(parse_create_time(full, 2, now, &zone)),
        "2024-03-04T21:00:00Z"
    );
    assert_eq!(
        gotime::format_rfc3339_nano(parse_create_time(short, 2, now, &zone)),
        format!("{year}-08-26T21:00:00Z")
    );
    // Без даты — «сейчас» только на первой странице.
    assert_eq!(parse_create_time("<li>", 1, now, &zone), now);
    assert!(parse_create_time("<li>", 2, now, &zone).is_zero());
    // Неверная дата с годом: короткая форма тоже не разбирается.
    let bad = r#"<span class="gray">Добавлен:</span>31 февраля 2024 в10:00"#;
    assert!(parse_create_time(bad, 2, now, &zone).is_zero());
    assert_eq!(parse_create_time(bad, 1, now, &zone), now);
}

#[test]
fn names() {
    let cases = [
        (
            "Katainaka no Ossan / Старик из деревни",
            ("Старик из деревни", "Katainaka no Ossan"),
            "Katainaka no Ossan",
        ),
        (
            "Shingeki (2013) TV / Атака титанов",
            ("Атака титанов", "Shingeki"),
            "Shingeki",
        ),
        ("Orig (2020) / Имя (TV)", ("Имя", "Orig"), "Orig"),
        ("A / B / C", ("B", "A"), "A"),
        (
            "Tom & Jerry / Том и Джерри",
            ("Том и Джерри", "Tom & Jerry"),
            "Tom & Jerry",
        ),
        ("!!! / ???", ("???", "!!!"), "!!!"),
        (" / Имя", ("Имя", ""), ""),
        ("Orig / ", ("", "Orig"), "Orig"),
        ("Просто имя [TV]", ("", ""), "Просто имя"),
        ("Имя | Name", ("", ""), "Имя"),
        ("[Group] / x", ("", ""), ""),
        ("(2013) / x", ("", ""), ""),
    ];
    for (title, (name, original), fallback) in cases {
        assert_eq!(
            parse_names(title),
            (name.to_string(), original.to_string()),
            "{title}"
        );
        assert_eq!(fallback_name(title), fallback, "{title}");
    }
}

#[test]
fn https_hosts() {
    let cases = [
        ("", ""),
        ("  ", ""),
        ("animelayer.ru", "https://animelayer.ru"),
        ("animelayer.ru/", "https://animelayer.ru/"),
        ("http://animelayer.ru", "https://animelayer.ru"),
        ("HTTP://animelayer.ru/", "https://animelayer.ru/"),
        ("https://animelayer.ru/", "https://animelayer.ru"),
        ("HTTPS://animelayer.ru//", "HTTPS://animelayer.ru"),
        (" https://animelayer.ru ", "https://animelayer.ru"),
        ("ftp://x", "https://ftp://x"),
    ];
    for (host, want) in cases {
        assert_eq!(ensure_https(host), want, "{host:?}");
    }
}

#[test]
fn torrent_sizes() {
    let deep = format!(
        "d4:junk{}{}4:infod6:lengthi8eee",
        "l".repeat(3000),
        "e".repeat(3000)
    );
    let junk = format!(
        "d4:junkl{}{}e4:infod6:lengthi8eee",
        "l".repeat(50),
        "e".repeat(50)
    );
    let cases: [(&str, i64, &str); 37] = [
        // Ключ словаря — только строка, и там, где словарь пропускается.
        ("d3:foodi1ei2ee4:infod6:lengthi1048576eee", 0, ""),
        (
            "d4:infod3:fooli1ei2ee6:lengthi1048576eee",
            1_048_576,
            "1.00 MB",
        ),
        (
            "d4:infod3:food1:ai1ee6:lengthi1048576eee",
            1_048_576,
            "1.00 MB",
        ),
        ("d4:infod3:foodi1ei2ee6:lengthi1048576eee", 0, ""),
        // ParseInt при переполнении даёт MinInt64 или MaxInt64, и сумма
        // переполняется дальше.
        (
            "d4:infod5:filesld6:lengthi-99999999999999999999eed6:lengthi1048576eeeee",
            -9_223_372_036_853_727_232,
            "",
        ),
        (
            "d4:infod5:filesld6:lengthi99999999999999999999eed6:lengthi1048576eeeee",
            -9_223_372_036_853_727_233,
            "",
        ),
        (
            "d4:infod6:lengthi-99999999999999999999e6:lengthi1048576eee",
            -9_223_372_036_853_727_232,
            "",
        ),
        ("d4:infod6:lengthi1536e4:name1:aee", 1536, "1.50 KB"),
        ("d4:infod6:lengthi1023eee", 1023, "1023.00 B"),
        ("d4:infod6:lengthi0eee", 0, ""),
        ("d4:infod6:lengthi-5eee", -5, ""),
        (
            "d4:infod5:filesld6:lengthi1048576eed6:lengthi1048576eee4:name1:aee",
            2_097_152,
            "2.00 MB",
        ),
        (
            "d4:infod5:filesld5:filesld6:lengthi10eed6:lengthi20eee6:lengthi5eeeee",
            35,
            "35.00 B",
        ),
        (
            "d4:infod6:lengthi1125899906842624eee",
            1_125_899_906_842_624,
            "1024.00 TB",
        ),
        (
            "d4:infod6:lengthi1152921504606846976eee",
            1_152_921_504_606_846_976,
            "1048576.00 TB",
        ),
        (
            "d4:infod6:lengthi9223372036854775807eee",
            i64::MAX,
            "8388608.00 TB",
        ),
        (
            "d4:infod5:filesld6:lengthi9223372036854775807eed6:lengthi10eeeee",
            -9_223_372_036_854_775_799,
            "",
        ),
        (
            "d4:infod6:lengthi99999999999999999999eee",
            i64::MAX,
            "8388608.00 TB",
        ),
        ("d4:infod6:lengthi1.5eee", 0, ""),
        ("d4:infod6:lengthi+7eee", 7, "7.00 B"),
        ("d4:infod6:length3:abcee", 0, ""),
        ("d8:announce3:abce", 0, ""),
        ("d4:infod6:lengthi7ee4:infod6:lengthi9eee", 7, "7.00 B"),
        (&junk, 8, "8.00 B"),
        (&deep, 8, "8.00 B"),
        ("d4:junkli1e", 0, ""),
        ("d4:junkl", 0, ""),
        ("d4:junkd1:a", 0, ""),
        ("d0:i5e4:infod6:lengthi3eee", 3, "3.00 B"),
        ("d4:infod5:filesi3e6:lengthi4eee", 4, "4.00 B"),
        ("d4:infod5:filesli3eee", 0, ""),
        ("d4:infod6:lengthi4e6:lengthi6eee", 10, "10.00 B"),
        ("Error: not found", 0, ""),
        ("", 0, ""),
        ("d4:infoi5ee", 0, ""),
        ("d4:info99:abc", 0, ""),
        ("d4:infod6:lengthi4e", 4, "4.00 B"),
    ];
    for (data, total, name) in cases {
        let label = &data[..data.len().min(60)];
        assert_eq!(torrent_total_size(data.as_bytes()), total, "{label}");
        assert_eq!(torrent_size_name(data.as_bytes()), name, "{label}");
    }
    // Вложенность, на которой рекурсия переполнила бы стек потока.
    let abyss = format!("d4:junk{}e4:infod6:lengthi1eee", "l".repeat(1_000_000));
    assert_eq!(torrent_total_size(abyss.as_bytes()), 0);
    let abyss = format!(
        "d4:junk{}{}4:infod6:lengthi1eee",
        "l".repeat(1_000_000),
        "e".repeat(1_000_000)
    );
    assert_eq!(torrent_total_size(abyss.as_bytes()), 1);
}

/// `Atoi` без ошибки: переполнение — MaxInt64. В синтетику эталона не
/// кладётся: Go-шный дамп теряет точность во float64.
#[test]
fn counter_overflow_is_max_int() {
    let body = r#"<div id="wrapper"><li class="torrent-item torrent-item-medium panel">
<a href="/torrent/abc/">Orig / Имя</a>
<i class="icon s-icons-upload"></i>99999999999999999999 <span>|</span>
<i class="icon s-icons-download"></i>12345678901234567890123 <span>|</span> 1 GB
<span class="gray">Добавлен:</span>5 марта 2024
<strong>Год выхода: </strong>2024</li>"#;
    let rows = listing(body, 2);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].sid, rows[0].pir), (i64::MAX, i64::MAX));
}

#[test]
fn durations_round_to_seconds() {
    let cases = [
        (Duration::from_millis(59_499), "59s"),
        (Duration::from_millis(59_500), "1m0s"),
        (Duration::from_secs(60), "1m0s"),
        (Duration::from_millis(400), "0s"),
        (Duration::from_millis(1_500), "2s"),
    ];
    for (d, want) in cases {
        assert_eq!(crate::godate::round_seconds(d), want, "{d:?}");
    }
}

// ------------------------------------------------------------- вход и сайт

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("animelayer must not need the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Default)]
struct Site {
    /// Ответ на вход: "ok", "folded", "partial", иначе отказ.
    login: &'static str,
    /// Сессия, которую узнаёт сайт (`layer_hash`).
    session: String,
    /// Номер выданной сессии.
    issued: u32,
    /// Каталог гостевой при любой куке.
    always_anonymous: bool,
    log: Vec<String>,
}

type Shared = Arc<Mutex<Site>>;

const CATALOG: &str = r#"<html><body><div id="wrapper"><div class="profile-menu"><a href="/auth/logout/">Выход</a></div></div></body></html>"#;
const GUEST: &str = r#"<html><body><div id="wrapper"><a href="/auth/login/">вход</a><a href="/auth/register/">регистрация</a></div></body></html>"#;

async fn site(shared: Shared) -> String {
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
            let shared = shared.clone();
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
                let mut h = HeaderMap::new();
                if uri.path() == "/auth/login/" {
                    s.issued += 1;
                    let n = s.issued;
                    match s.login {
                        "ok" | "partial" => {
                            s.session = format!("h{n}");
                            let hash = format!("layer_hash=h{n}; path=/; HttpOnly");
                            h.append(header::SET_COOKIE, hash.parse().unwrap());
                            if s.login == "ok" {
                                h.append(header::SET_COOKIE, "layer_id=7; path=/".parse().unwrap());
                                let sess = format!("PHPSESSID=s{n}; path=/");
                                h.append(header::SET_COOKIE, sess.parse().unwrap());
                            }
                        }
                        "folded" => {
                            s.session = format!("h{n}");
                            let line = format!("layer_hash=h{n}; path=/, layer_id=7; path=/");
                            h.append(header::SET_COOKIE, line.parse().unwrap());
                        }
                        _ => {
                            h.append(
                                header::SET_COOKIE,
                                "PHPSESSID=guest; path=/".parse().unwrap(),
                            );
                            return (StatusCode::OK, h, "<html>Неверный пароль</html>")
                                .into_response();
                        }
                    }
                    h.insert(header::LOCATION, "/".parse().unwrap());
                    return (StatusCode::FOUND, h).into_response();
                }
                let member = !s.session.is_empty()
                    && cookie.contains(&format!("layer_hash={}", s.session))
                    && !s.always_anonymous;
                let page = if member { CATALOG } else { GUEST };
                let resp: Response = (StatusCode::OK, page).into_response();
                resp
            }
        },
    );
    tls::serve(app).await
}

fn parser(host: &str, user: &str, cookie: &str) -> (tempfile::TempDir, Parser) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.animelayer;
    ts.host = host.into();
    ts.parse_delay = 0;
    ts.insecure_skip_verify = true;
    ts.cookie = cookie.into();
    ts.login.u = user.into();
    ts.login.p = "p&w ё".into();
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), Arc::new(NoFlare));
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    (dir, Parser::new(ctx))
}

async fn served(login: &'static str) -> (String, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Site {
        login,
        ..Site::default()
    }));
    (site(shared.clone()).await, shared)
}

#[tokio::test]
async fn login_reads_the_session_cookies() {
    for (mode, want) in [
        ("ok", "layer_hash=h1;layer_id=7;PHPSESSID=s1"),
        // Go делит строку Set-Cookie по «, »: склеенные куки тоже находятся.
        ("folded", "layer_hash=h1;layer_id=7"),
    ] {
        let (host, shared) = served(mode).await;
        let (_dir, p) = parser(&host, "u", "");
        assert_eq!(p.take_login().await.unwrap(), want, "{mode}");
        let log = shared.lock().unwrap().log.clone();
        assert_eq!(
            log,
            ["POST /auth/login/ cookie= body=login=u&password=p%26w+%D1%91"],
            "{mode}"
        );
    }
}

#[tokio::test]
async fn login_failures() {
    let (host, _) = served("partial").await;
    let (_dir, p) = parser(&host, "u", "");
    let e = p.take_login().await.unwrap_err();
    assert_eq!(
        e.message,
        "animelayer: login POST returned 302 without layer_hash/layer_id cookies"
    );
    assert!(!e.not_authorized);

    let (host, _) = served("reject").await;
    let (_dir, p) = parser(&host, "u", "");
    let e = p.take_login().await.unwrap_err();
    assert_eq!(
        e.message,
        "animelayer: login POST returned 200 without layer_hash/layer_id cookies"
    );

    let (_dir, p) = parser("", "u", "");
    let e = p.take_login().await.unwrap_err();
    assert_eq!(e.message, "animelayer: host is not configured");

    let (_dir, p) = parser(&host, " ", "");
    let e = p.take_login().await.unwrap_err();
    assert_eq!(
        e.message,
        "animelayer: no cookie and no login credentials configured: not authorized"
    );
    assert!(e.not_authorized);
}

/// Пауза — минута от любой попытки, удачной тоже; сброс куки её снимает.
#[tokio::test]
async fn login_cooldown() {
    let (host, shared) = served("reject").await;
    let (_dir, p) = parser(&host, "u", "");
    assert!(p.ensure_cookie().await.is_err());
    let e = p.ensure_cookie().await.unwrap_err();
    assert!(
        e.message == "animelayer: login cooldown, retry in 1m0s"
            || e.message == "animelayer: login cooldown, retry in 59s",
        "{}",
        e.message
    );
    assert!(!e.not_authorized);
    assert_eq!(shared.lock().unwrap().log.len(), 1);
    p.invalidate_cookie();
    shared.lock().unwrap().login = "ok";
    assert_eq!(
        p.ensure_cookie().await.unwrap(),
        "layer_hash=h2;layer_id=7;PHPSESSID=s2"
    );
    // Живая кука — без входа.
    assert_eq!(
        p.ensure_cookie().await.unwrap(),
        "layer_hash=h2;layer_id=7;PHPSESSID=s2"
    );
    assert_eq!(shared.lock().unwrap().log.len(), 2);
    assert_eq!(
        p.ctx.fetcher.sessions().load_auth("127.0.0.1").0,
        "layer_hash=h2;layer_id=7;PHPSESSID=s2"
    );
}

/// Кука из конфига отключает вход, а гостевая страница с ней — сразу отказ.
#[tokio::test]
async fn the_give_up_path_is_an_authorization_failure() {
    let (host, shared) = served("ok").await;
    let (_dir, p) = parser(&host, "stub-user", "stub=cookie");
    let e = p
        .fetch_listing(&format!("{host}/torrents/anime/"), 1)
        .await
        .unwrap_err();
    assert_eq!(
        e.message,
        "animelayer: page 1 is still served anonymously (/auth/login/) after a fresh login: not authorized"
    );
    assert!(e.not_authorized);
    assert_eq!(shared.lock().unwrap().log.len(), 1);
}

#[tokio::test]
async fn authorize_paths() {
    // Мёртвая сохранённая сессия: проверка, сброс, вход, проверка.
    let (host, shared) = served("ok").await;
    let (_dir, p) = parser(&host, "u", "");
    p.lock_session().cookie = "layer_hash=old;layer_id=7".into();
    p.authorize().await.unwrap();
    let paths: Vec<String> = shared
        .lock()
        .unwrap()
        .log
        .iter()
        .map(|l| l.split(" body=").next().unwrap().to_string())
        .collect();
    assert_eq!(
        paths,
        [
            "GET /torrents/anime/ cookie=layer_hash=old;layer_id=7",
            "POST /auth/login/ cookie=",
            "GET /torrents/anime/ cookie=layer_hash=h1;layer_id=7;PHPSESSID=s1",
        ]
    );

    // Свежая сессия всё равно гостевая.
    shared.lock().unwrap().always_anonymous = true;
    p.invalidate_cookie();
    let e = p.authorize().await.unwrap_err();
    assert_eq!(
        e.message,
        "animelayer: session cookie is not authorized: not authorized: a freshly issued cookie was still served the anonymous catalog"
    );
    assert!(e.not_authorized);
    assert_eq!(p.lock_session().cookie, "");

    // Кука из конфига не обновляется.
    let (_dir, p) = parser(&host, "u", "layer_hash=cfg");
    let e = p.authorize().await.unwrap_err();
    assert_eq!(
        e.message,
        "animelayer: session cookie is not authorized: not authorized: replace the cookie in init.yaml"
    );

    // Вход не настроен: нужен и логин, и пароль.
    let (_dir, p) = parser(&host, "", "");
    let e = p.authorize().await.unwrap_err();
    assert!(e.not_authorized);
    assert_eq!(
        e.message,
        "animelayer: no cookie and no login credentials configured: not authorized"
    );

    // Хоста нет: проверка куки падает, это не отказ авторизации.
    let (_dir, p) = parser("", "", "layer_hash=cfg");
    let e = p.authorize().await.unwrap_err();
    assert_eq!(
        e.message,
        "animelayer: cookie check failed: animelayer: host is not configured"
    );
    assert!(!e.not_authorized);
    let reply = ParseResult::reply_parsed(p.parse(1).await);
    assert_eq!(reply.status, 500);
    assert_eq!(reply.body["status"], "work_login");
}

#[tokio::test]
async fn parse_flags() {
    let (_dir, p) = parser("", "", "");
    p.busy.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.parse(1).await.unwrap().status, "work");
    p.busy.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut cfg = (*p.ctx.config()).clone();
    cfg.disable_trackers = vec![" AnimeLayer ".into()];
    p.ctx.set_config(cfg);
    assert_eq!(p.parse(1).await.unwrap().status, "disabled");
}

#[test]
fn reply_names_the_count_parsed() {
    let mut r = ParseResult::with_status("ok");
    r.fetched = 3;
    r.added = 1;
    r.skipped = 2;
    let got = ParseResult::reply_parsed(Ok(r));
    assert_eq!(got.status, 200);
    assert_eq!(
        got.body,
        serde_json::json!({"status": "ok", "parsed": 3, "added": 1, "updated": 0,
            "skipped": 2, "failed": 0, "text": "parsed=3 +1 ~0 =2 failed=0"})
    );
}
