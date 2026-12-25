//! Тесты rutor: разбор строк, дат и названий; операции против поддельного
//! каталога там, где эталон Go их не различает.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::Uri;
use axum::response::IntoResponse;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;

use super::*;

fn fixed_zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(3))
}

#[test]
fn dates_match_go_layout_and_local_zone() {
    let zone = fixed_zone();
    let cases = [
        ("19 Дек 26", "2026-12-18T21:00:00Z"),
        ("7 янв. 00", "2000-01-06T21:00:00Z"),
        ("1 March 68", "2068-02-29T21:00:00Z"),
        ("31 Dec 69", "1969-12-30T21:00:00Z"),
        ("29 фев 24", "2024-02-28T21:00:00Z"),
    ];
    for (raw, want) in cases {
        let got = parse_create_time(raw, &zone).map(gotime::format_rfc3339_nano);
        assert_eq!(got.as_deref(), Some(want), "{raw}");
    }
    for raw in ["30 фев 26", "0 янв 26", "32 Dec 26", "19 Xxx 26", ""] {
        assert!(parse_create_time(raw, &zone).is_none(), "{raw}");
    }
}

#[test]
fn every_parse_title_branch_is_preserved() {
    let cases = [
        (
            "1",
            "Русское / Украинское / Original (2024) WEB",
            ("Русское", "Original", 2024),
        ),
        (
            "17",
            "Русское / Original (2023) UKR",
            ("Русское", "Original", 2023),
        ),
        ("5", "Наш фильм (2022) WEB", ("Наш фильм", "", 2022)),
        (
            "4",
            "Сериал / Сезон / Серии / Original [S01] (2021)",
            ("Сериал", "Original", 2021),
        ),
        (
            "4",
            "Сериал / Сезон / Original [S01] (2020-2021)",
            ("Сериал", "Original", 2020),
        ),
        (
            "4",
            "Сериал / Original [S01] (2019)",
            ("Сериал", "Original", 2019),
        ),
        (
            "16",
            "Наш сериал [S01] (2018-2019)",
            ("Наш сериал", "", 2018),
        ),
        (
            "12",
            "Док / Среднее / Original [WEB] (2017)",
            ("Док", "Original", 2017),
        ),
        (
            "6",
            "Шоу / Original [WEB] (2016-2017)",
            ("Шоу", "Original", 2016),
        ),
        (
            "7",
            "Мульт / Среднее / Original (2015)",
            ("Мульт", "Original", 2015),
        ),
        ("10", "Аниме / Original (2014)", ("Аниме", "Original", 2014)),
        ("15", "Юмор [WEB] (2013-2014)", ("Юмор", "", 2013)),
        ("13", "Спорт (2012)", ("Спорт", "", 2012)),
    ];
    for (cat, title, (name, original, year)) in cases {
        assert_eq!(
            parse_title(cat, title),
            (name.to_string(), original.to_string(), year),
            "{cat}: {title}"
        );
    }
}

#[test]
fn page_fields_are_unescaped_once_and_whitespace_is_go_like() {
    let html = r#"<table><tr class="gai"><td>19&nbsp;Dec&nbsp;26</td><td><a class="downgif" href="//d/1">d</a><a href="magnet:?xt=urn:btih:0000000000000000000000000000000000000001&amp;dn=x">m</a><a href="/torrent/90001/synthetic">Tom &amp;amp; Jerry / Tom &amp;amp; Jerry (1940)</a><td align="right">1&nbsp; GB</td><span class="green"><img src="u">&nbsp;7</span><span class="red">&nbsp;3</span></tr></table>"#;
    let rows = parse_page_html(
        "http://host",
        "1",
        html,
        GoTime::from_unix(1_700_000_000, 0),
        &fixed_zone(),
    );
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["title"], "Tom &amp; Jerry / Tom &amp; Jerry (1940)");
    assert_eq!(row["name"], "Tom &amp; Jerry");
    assert_eq!(row["sizeName"], "1 GB");
    assert_eq!(
        row["magnet"],
        "magnet:?xt=urn:btih:0000000000000000000000000000000000000001&dn=x"
    );
    assert_eq!(row["createTime"], "2026-12-18T21:00:00Z");
}

#[test]
fn category_filters_and_types_match_go() {
    assert_eq!(types_for_category("5"), &["movie"]);
    assert_eq!(types_for_category("12"), &["docuserial", "documovie"]);
    assert_eq!(types_for_category("7"), &["multfilm", "multserial"]);
    assert!(types_for_category("2").is_empty());
    assert_eq!(fallback_name(" Имя | подзаголовок (2020) "), "Имя");
}

#[test]
fn task_pager_uses_the_largest_matching_browse_page() {
    let html = r#"
        <a href="/browse/1/7/0/0">one</a>
        <a href="/browse/12/7/0/0">twelve</a>
        <a href="/browse/999999999999999999999999/7/0/0">overflow</a>
        <a href="/browse/80/7/1/0">wrong tail</a>
        <a href="/browse/x/7/0/0">not a number</a>
    "#;
    assert_eq!(max_browse_page(html), 12);
    assert_eq!(max_browse_page("no pager"), 0);
}

/// Сиды и личи сверх int64: `strconv.Atoi` отдаёт предел, ошибка отброшена.
/// В эталон такая строка не идёт: Go-шный дамп читает бакет через `any`, и
/// число теряет точность во float64.
#[test]
fn peer_overflow_clamps_like_atoi() {
    let html = r#"<tr class="gai"><td>19 Dec 26</td><td><a class="downgif" href="//d/1">d</a><a href="magnet:?xt=urn:btih:1">m</a><a href="/torrent/1/x">Имя / Name (2020)</a><td align="right">1 GB</td><span class="green"><img src="u">&nbsp;999999999999999999999999</span><span class="red">&nbsp;0010</span></tr>"#;
    let rows = parse_page_html(
        "http://host",
        "1",
        html,
        GoTime::from_unix(1_700_000_000, 0),
        &fixed_zone(),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sid"], serde_json::json!(i64::MAX));
    assert_eq!(rows[0]["pir"], serde_json::json!(10));
}

/// `UpdatedToday`: макеты `time.Parse`, без обрезки пробелов; строка без
/// смещения — UTC, и её дата сравнивается как есть.
#[test]
fn task_dates_follow_go_layouts() {
    let zone = fixed_zone();
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(zone.clone())
        .date();
    let task = |s: &str| Task {
        update_time: s.into(),
        ..Task::new(0)
    };
    let mut marked = Task::new(0);
    marked.mark_today_in(&zone);
    assert!(cycle::updated_today_go(&marked, &zone));
    assert!(cycle::updated_today_go(
        &task(&format!("{today}T12:00:00")),
        &zone
    ));
    assert!(cycle::updated_today_go(
        &task(&format!("{today}T12:00:00.5")),
        &zone
    ));
    assert!(!cycle::updated_today_go(
        &task(&format!(" {}", marked.update_time)),
        &zone
    ));
    assert!(
        !cycle::updated_today_go(&task(&today.to_string()), &zone),
        "date only"
    );
    assert!(!cycle::updated_today_go(&task(NEVER), &zone));
    assert!(!cycle::updated_today_go(&task(""), &zone));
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

const ROW: &str = r#"<tr class="gai"><td>19 Dec 26</td><td><a class="downgif" href="//d/1">d</a><a href="magnet:?xt=urn:btih:1">m</a><a href="/torrent/1/x">Имя / Name (2020)</a><td align="right">1 GB</td><span class="green"><img src="u">&nbsp;1</span><span class="red">&nbsp;1</span></tr>"#;

/// Каталог: в каждом разделе одна раздача и пейджер до страницы 7; на
/// разделе `broken` соединение рвётся.
async fn catalog(broken: &'static str) -> (Parser, Arc<AtomicUsize>, tempfile::TempDir) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let counter = counter.clone();
        async move {
            let parts: Vec<&str> = uri.path().trim_matches('/').split('/').collect();
            let cat = parts.get(2).copied().unwrap_or_default();
            if cat == broken {
                let abort = futures_util::stream::once(async {
                    Err::<axum::body::Bytes, _>(std::io::Error::other("abort"))
                });
                return Body::from_stream(abort).into_response();
            }
            counter.fetch_add(1, Ordering::SeqCst);
            axum::response::Html(format!(
                r#"<table>{ROW}</table><a href="/browse/7/{cat}/0/0">8</a>"#
            ))
            .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.rutor.host = host;
    cfg.trackers.rutor.parse_delay = 0;
    let db = Arc::new(Db::new(cfg.clone(), dir.path()));
    let fetcher = Fetcher::new(cfg.clone(), dir.path(), Arc::new(NoFlare));
    let ctx = Arc::new(Ctx::new(cfg, db, fetcher, dir.path()));
    (Parser::new(ctx), hits, dir)
}

/// Раздел, который не ответил, пропускается; остальные получают страницы.
#[tokio::test(flavor = "multi_thread")]
async fn updatetasksparse_skips_a_failing_category() {
    let (parser, hits, _dir) = catalog("5").await;
    let tasks = parser
        .update_tasks_parse()
        .await
        .expect("update_tasks_parse");
    assert!(!tasks.contains_key("5"), "{:?}", tasks.keys());
    assert_eq!(tasks.len(), CATEGORIES.len() - 1);
    assert_eq!(tasks["1"].len(), 8, "pages 0..=7");
    assert_eq!(hits.load(Ordering::SeqCst), CATEGORIES.len() - 1);
}

/// `parselatest` без `pages` — по 5 страниц с начала каждого раздела.
#[tokio::test(flavor = "multi_thread")]
async fn parselatest_defaults_to_five_pages() {
    let (parser, hits, _dir) = catalog("").await;
    parser
        .lock_tasks()
        .insert("1".into(), (0..8).rev().map(Task::new).collect());
    let out = parser.parse_latest(0).await.expect("parse_latest");
    assert_eq!(out, "1 - 0\n1 - 1\n1 - 2\n1 - 3\n1 - 4\n");
    assert_eq!(hits.load(Ordering::SeqCst), 5);
}
