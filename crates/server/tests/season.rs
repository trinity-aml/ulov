//! Фильтр выдачи по сезону и серии (`season`, `ep`, сезон в тексте запроса) —
//! осознанное отличие от Go, поэтому эталона нет: запросы идут через
//! `Server::handle` к синтетической базе. Разбор названий проверяют тесты
//! `ulov-filedb` (`seasonfilter_tests.rs`), здесь — где и когда он применяется.

use std::path::Path;
use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, Method};
use regex::Regex;
use serde_json::{Value, json};
use ulov_filedb::tracks::TracksDb;
use ulov_filedb::{Bucket, Db, GoTime, name_to_hash};
use ulov_server::{Request, Server, VersionInfo};

/// User-Agent клиента NUM: у него запрос «Русское Original» делится на названия.
const NUM_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/106.0.0.0 Safari/537.36";

/// Раздачи сериала, новые первыми: имя в тесте, название, трекер, infohash.
const RELEASES: &[(&str, &str, &str, &str)] = &[
    // Сезон сохранён (`2 сезон`), серии — в названии.
    (
        "words",
        "Дандадан (2 сезон: 1-12 серии из 12) / Dan Da Dan / 2025 / WEBRip",
        "nnmclub",
        "01",
    ),
    // Сезон только в названии.
    (
        "tv2",
        "Дандадан (ТВ-2) / Dan Da Dan [TV] [6 из 12]",
        "rutracker",
        "02",
    ),
    (
        "guess",
        "Dan Da Dan | Дандадан [2024, TV, 12 из 12] WEBRip",
        "animelayer",
        "03",
    ),
    (
        "count",
        "Дандадан / Dan Da Dan [10/12] [Япония, 2024]",
        "rutracker",
        "04",
    ),
    ("pack", "Дандадан [S01-S03] (2024-2026)", "rutor", "05"),
    ("mark", "Дандадан / Dan Da Dan [02x05 из 12]", "rutor", "06"),
    (
        "absolute",
        "[SubsPlease] Dan Da Dan - 16 (1080p)",
        "subsplease",
        "07",
    ),
    // Сквозная нумерация долгого сериала.
    (
        "long",
        "Дандадан (1170 из 1200) / Dan Da Dan",
        "anidub",
        "08",
    ),
    (
        "tv1",
        "Дандадан (ТВ-1) / Dan Da Dan [TV] [12 из 12]",
        "rutracker",
        "09",
    ),
    // Второй сезон, но в форме aniliberty об этом не узнать.
    (
        "own",
        "Дандадан 2 / Dan Da Dan 2 / 2026 / [WEB-DL 1080p][AVC][1-12]",
        "aniliberty",
        "0a",
    ),
];

fn put(db: &Db, name: &str, orig: &str, rows: &[(&str, &str, &str, &str)]) {
    let bucket: Bucket = rows
        .iter()
        .enumerate()
        .map(|(i, (id, title, tracker, hash))| {
            let url = format!("https://{tracker}.test/{id}");
            let time = format!("2024-06-{:02}T00:00:00Z", 28 - i);
            let Value::Object(t) = json!({
                "trackerName": tracker, "url": url, "title": title, "name": name,
                "originalname": orig, "types": ["anime", "serial"], "createTime": time,
                "updateTime": time, "sid": 5, "pir": 1, "sizeName": "1 GB",
                "magnet": format!("magnet:?xt=urn:btih:{}", hash.repeat(20)),
            }) else {
                unreachable!()
            };
            (url, Some(t.into()))
        })
        .collect();
    db.save_bucket(&name_to_hash(name, orig), bucket, GoTime::now());
}

fn server(dir: &Path, yaml: &str) -> Arc<Server> {
    let data = dir.join("Data");
    std::fs::create_dir_all(&data).unwrap();
    let (cfg, warnings) = ulov_config::parse(yaml);
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    let tracks = Arc::new(TracksDb::new(&data));
    let version = VersionInfo {
        version: "dev".into(),
        git_sha: "unknown".into(),
        git_branch: "unknown".into(),
        build_date: String::new(),
    };
    let s = Server::new(cfg, db, tracks, version);
    s.set_work_dir(dir);
    s
}

async fn get(s: &Arc<Server>, url: &str, agent: &str) -> String {
    let mut headers = HeaderMap::new();
    headers.insert("User-Agent", HeaderValue::from_str(agent).unwrap());
    let encoded: String = url
        .bytes()
        .map(|b| match b {
            b' ' => "+".into(),
            0x80.. => format!("%{b:02X}"),
            _ => char::from(b).to_string(),
        })
        .collect();
    let req = Request::from_target(
        Method::GET,
        &encoded,
        headers,
        Some("127.0.0.1".parse().unwrap()),
    )
    .unwrap();
    let r = s.handle(req).await;
    assert_eq!(r.status, 200, "{url}");
    let body = String::from_utf8(r.body).unwrap();
    // Служебное поле слитых раздач наружу не выходит.
    assert!(!body.contains("_merged"), "{url}: {body}");
    body
}

/// Какие раздачи в ответе и в каком порядке: по infohash, у каждой он свой.
fn ids(body: &str, rows: &[(&str, &str, &str, &str)]) -> Vec<String> {
    let mut found: Vec<(usize, &str)> = rows
        .iter()
        .filter_map(|(id, _, _, hash)| {
            let at = body.find(&format!("urn:btih:{}", hash.repeat(20)))?;
            Some((at, *id))
        })
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, id)| id.to_string()).collect()
}

const TORZNAB: &str = "/torznab/api?t=tvsearch&";
const JACKETT: &str = "/api/v2.0/indexers/all/results?";
const PROWLARR: &str = "/api/v1/search?";

const ALL: &[&str] = &[
    "words", "tv2", "guess", "count", "pack", "mark", "absolute", "long", "tv1", "own",
];

/// Первый сезон, названный или по сериям.
const FIRST: &[&str] = &["guess", "count", "pack", "absolute", "long", "tv1", "own"];

/// Без раздач, где первый сезон — догадка по «12 из 12».
const NOT_GUESSED: &[&str] = &[
    "words", "tv2", "pack", "mark", "absolute", "long", "tv1", "own",
];

#[tokio::test(flavor = "multi_thread")]
async fn every_search_api_filters_by_season() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    put(&s.db, "Дандадан", "Dan Da Dan", RELEASES);
    for (query, want) in [
        ("q=Дандадан", ALL),
        ("q=Дандадан&season=0", ALL),
        ("q=Дандадан&season=x&ep=5", ALL),
        ("q=Дандадан&ep=5", ALL),
        ("q=Дандадан&season=2", &["words", "tv2", "pack", "mark"][..]),
        // Пачка сезонов по серии не проверяется.
        (
            "q=Дандадан&season=2&ep=5",
            &["words", "tv2", "pack", "mark"],
        ),
        ("q=Дандадан&season=2&ep=6", &["words", "tv2", "pack"]),
        ("q=Дандадан&season=2&ep=7", &["words", "pack"]),
        ("q=Дандадан&season=2&episode=7", &["words", "pack"]),
        ("q=Дандадан&season=2&ep=0&episode=7", &["words", "pack"]),
        // `ep` главнее `episode`.
        (
            "q=Дандадан&season=2&ep=6&episode=13",
            &["words", "tv2", "pack"],
        ),
        ("q=Дандадан&season=2&ep=13", &["pack"]),
        ("q=Дандадан&season=1", FIRST),
        (
            "q=Дандадан&season=1&ep=11",
            &["guess", "pack", "long", "tv1", "own"],
        ),
        ("q=Дандадан&season=1&ep=16", &["pack", "absolute", "long"]),
        ("q=Дандадан&season=1&ep=1170", &["pack", "long"]),
        ("q=Дандадан&season=4", &[]),
        // Ежедневную передачу Sonarr ищет датой: год — не сезон, фильтра нет.
        ("q=Дандадан&season=2026&ep=12/24", ALL),
        ("q=Дандадан&season=2026", ALL),
        ("q=Дандадан&season=2026&ep=5", ALL),
        ("q=Дандадан S02&season=2026&ep=12/24", ALL),
        ("q=Дандадан&season=1899", &[]),
        // Сезон в тексте: уходят только раздачи, где он — догадка по сериям.
        ("q=Дандадан S02", NOT_GUESSED),
        ("query=Дандадан S02E05", NOT_GUESSED),
        ("Query=Дандадан S02", NOT_GUESSED),
        ("q=Дандадан S01", ALL),
        ("q=Дандадан 2 сезон", ALL),
        // Параметр главнее текста.
        ("q=Дандадан S02&season=1", FIRST),
        // Точный поиск по названию фильтруется так же.
        ("title=Дандадан&season=2&ep=7", &["words", "pack"]),
    ] {
        for api in [TORZNAB, JACKETT, PROWLARR] {
            // Второй раз — из кэша: ключ кэша включает сезон и серию.
            for _ in 0..2 {
                let body = get(&s, &format!("{api}{query}"), "test").await;
                assert_eq!(ids(&body, RELEASES), want, "{api}{query}");
            }
        }
        let body = get(&s, &format!("{TORZNAB}{query}"), "test").await;
        assert!(
            body.contains(&format!(r#"offset="0" total="{}""#, want.len())),
            "{query}: {body}"
        );
    }
    // Сезон — из того текста, который искали: из двух параметров Torznab берёт
    // `q`, а остальные — `query`.
    for (api, want) in [(TORZNAB, 10), (JACKETT, 8), (PROWLARR, 8)] {
        let url = format!("{api}q=Дандадан&query=Дандадан S02");
        assert_eq!(
            ids(&get(&s, &url, "test").await, RELEASES).len(),
            want,
            "{api}"
        );
    }
    // Вместе с фильтром по трекеру.
    for (path, want) in [
        (
            "/api/v2.0/indexers/rutor/results?q=Дандадан&season=2",
            &["pack", "mark"][..],
        ),
        (
            "/api/v2.0/indexers/rutor/results/torznab/api?q=Дандадан&season=2&ep=7",
            &["pack"],
        ),
    ] {
        assert_eq!(ids(&get(&s, path, "test").await, RELEASES), want, "{path}");
    }
}

/// Фильтр стоит до окна: `total` считает только подходящие раздачи, а
/// `offset` и `limit` отсчитываются от них.
#[tokio::test(flavor = "multi_thread")]
async fn the_window_is_cut_after_the_filter() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    put(&s.db, "Дандадан", "Dan Da Dan", RELEASES);
    for (window, offset, want) in [
        ("limit=2", 0, &["words", "tv2"][..]),
        ("limit=2&offset=1", 1, &["tv2", "pack"]),
        ("limit=2&offset=3", 3, &["mark"]),
        ("offset=4", 4, &[]),
    ] {
        let url = format!("{TORZNAB}q=Дандадан&season=2&{window}");
        let body = get(&s, &url, "test").await;
        assert_eq!(ids(&body, RELEASES), want, "{window}");
        assert!(
            body.contains(&format!(r#"offset="{offset}" total="4""#)),
            "{window}: {body}"
        );
    }
}

/// `/api/v1.0/torrents`: запись без `seasons` проверяется по названию, и у
/// сезона из параметра, и у сезона, взятого из текста запасным запросом.
#[tokio::test(flavor = "multi_thread")]
async fn v1_torrents_read_the_season_from_the_title() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    put(&s.db, "Дандадан", "Dan Da Dan", RELEASES);
    let second = &["words", "tv2", "pack", "mark"][..];
    for (query, want) in [
        ("search=Дандадан", ALL),
        ("search=Дандадан&season=2", second),
        ("search=Дандадан&season=1", FIRST),
        ("search=Дандадан&season=4", &[]),
        // Здесь фильтр был и у Go, и год остаётся номером сезона.
        ("search=Дандадан&season=2026", &[]),
        ("search=Дандадан 2 сезон", second),
        ("search=Дандадан S02E05", second),
        ("search=Дандадан S01&season=2", second),
    ] {
        let body = get(&s, &format!("/api/v1.0/torrents?{query}"), "test").await;
        assert_eq!(ids(&body, RELEASES), want, "{query}");
    }
}

/// Атрибуты `season` и `episode` раздачи в Torznab, в том порядке, что в ответе.
#[tokio::test(flavor = "multi_thread")]
async fn torznab_attributes_come_from_the_title() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    put(&s.db, "Дандадан", "Dan Da Dan", RELEASES);
    let body = get(&s, &format!("{TORZNAB}q=Дандадан"), "test").await;
    let attr = Regex::new(r#"name="(season|episode|ep)" value="([^"]*)""#).unwrap();
    for (item, (id, want)) in body.split("<item>").skip(1).zip([
        ("words", "season=2"),
        ("tv2", "season=2"),
        // Первый сезон по догадке — не повод его объявлять.
        ("guess", ""),
        ("count", ""),
        ("pack", ""),
        ("mark", "season=2 episode=5"),
        ("absolute", ""),
        ("long", ""),
        ("tv1", "season=1"),
        ("own", ""),
    ]) {
        assert_eq!(ids(item, RELEASES), [id]);
        let got: Vec<String> = attr
            .captures_iter(item)
            .map(|c| format!("{}={}", &c[1], &c[2]))
            .collect();
        assert_eq!(got.join(" "), want, "{id}");
    }
    assert_eq!(body.matches("<item>").count(), RELEASES.len());
}

/// Слитая раздача проходит, если сезон назван хоть у одного из трекеров: в
/// выдаче остаются название и `seasons` только одной записи.
#[tokio::test(flavor = "multi_thread")]
async fn a_merged_release_passes_by_any_tracker() {
    const ROWS: &[(&str, &str, &str, &str)] = &[
        ("plain", "Дандадан / Dan Da Dan [2025]", "rutor", "0a"),
        (
            "named",
            "Дандадан (ТВ-2) / Dan Da Dan [TV] [6 из 12]",
            "rutracker",
            "0a",
        ),
        ("guess", "Дандадан (12 из 12) / Dan Da Dan", "nnmclub", "0b"),
        // Название kinozal вытесняет чужое, но сезон был назван в нём.
        ("season3", "Дандадан [S03]", "bitru", "0c"),
        ("kinozal", "Дандадан / Dan Da Dan / 2026", "kinozal", "0c"),
        ("first", "Дандадан [12/12]", "rutracker", "0d"),
        ("same", "Дандадан (12 из 12)", "anidub", "0d"),
    ];
    let hashes = [
        ("two", "", "", "0a"),
        ("one", "", "", "0b"),
        ("three", "", "", "0c"),
        ("both", "", "", "0d"),
    ];
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    put(&s.db, "Дандадан", "Dan Da Dan", ROWS);
    for (query, want) in [
        ("q=Дандадан", &["two", "one", "three", "both"][..]),
        ("q=Дандадан&season=2", &["two"]),
        ("q=Дандадан&season=2&ep=6", &["two"]),
        ("q=Дандадан&season=2&ep=7", &[]),
        ("q=Дандадан&season=3", &["three"]),
        ("q=Дандадан&season=1", &["one", "both"]),
        ("q=Дандадан S02", &["two", "three"]),
    ] {
        for api in [TORZNAB, JACKETT, PROWLARR] {
            let body = get(&s, &format!("{api}{query}"), "test").await;
            assert_eq!(ids(&body, &hashes), want, "{api}{query}");
        }
    }
    let body = get(&s, &format!("{JACKETT}q=Дандадан&season=2"), "test").await;
    let body: Value = serde_json::from_str(&body).unwrap();
    let row = &body["Results"][0];
    assert_eq!(row["Title"], "Дандадан / Dan Da Dan [2025]");
    assert_eq!(row["Tracker"], "rutor, rutracker");

    // Без слияния каждая запись отвечает за себя.
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "mergeduplicates: false\n");
    put(&s.db, "Дандадан", "Dan Da Dan", ROWS);
    let body = get(&s, &format!("{JACKETT}q=Дандадан&season=2"), "test").await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["Results"].as_array().unwrap().len(), 1);
    assert_eq!(body["Results"][0]["Tracker"], "rutracker");
}

/// C# (`a6e1850`) искал голый «S01» из запроса «Имя 2019 S01» как название, и
/// находились первые сезоны чужих сериалов. Здесь такого запроса нет: у клиента
/// NUM «S01» становится оригинальным названием, но ищется только целиком, а
/// запасные запросы метку сезона вырезают.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_season_token_is_not_searched_as_a_title() {
    const OTHER: &[(&str, &str, &str, &str)] = &[(
        "other",
        "Чужой сериал / Other Show S01 (2019)",
        "rutor",
        "0e",
    )];
    for agent in ["test", NUM_USER_AGENT] {
        // Свой сервер на клиента: User-Agent в ключ кэша не входит.
        let tmp = tempfile::tempdir().unwrap();
        let s = server(tmp.path(), "");
        put(&s.db, "Чужой сериал", "Other Show S01", OTHER);
        for query in [
            "абвгдежз 2019 S01",
            "абвгдежз S01",
            "абвгдежз S01 2019",
            "абвгдежз 2019 S01.",
            "абвгдежз S01E02",
        ] {
            for api in [
                "/torznab/api?q=",
                "/api/v2.0/indexers/all/results?q=",
                "/api/v1/search?query=",
                "/api/v1.0/torrents?search=",
            ] {
                let body = get(&s, &format!("{api}{query}"), agent).await;
                assert!(ids(&body, OTHER).is_empty(), "{agent}: {api}{query}");
            }
        }
        // Раздача достижима: своим названием, а «S01» — как весь запрос.
        for query in ["Чужой сериал", "S01"] {
            let url = format!("/api/v2.0/indexers/all/results?q={query}");
            let body = get(&s, &url, agent).await;
            assert_eq!(ids(&body, OTHER), ["other"], "{agent}: {query}");
        }
    }
    // Клиенту NUM она находится и парой названий — «S01» в ней целиком.
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    put(&s.db, "Чужой сериал", "Other Show S01", OTHER);
    let url = "/api/v2.0/indexers/all/results?q=Чужой сериал Other Show S01";
    assert_eq!(ids(&get(&s, url, NUM_USER_AGENT).await, OTHER), ["other"]);
}

/// Для Sonarr название начинается с имени сериала и сезона: русских пометок он
/// не читает. Какие формы он понимает, сверено с его `/api/v3/parse`.
#[tokio::test(flavor = "multi_thread")]
async fn series_titles_start_with_a_mark_sonarr_reads() {
    let titles = |body: &str| -> Vec<String> {
        body.split("<title>")
            .skip(2)
            .map(|x| x.split("</title>").next().unwrap().to_string())
            .collect()
    };
    let marked = [
        "Dan Da Dan S02E01-E12 / Дандадан (2 сезон",
        "Dan Da Dan S02E01-E06 / Дандадан (ТВ-2)",
        // Разделителя « / » нет, а кириллица есть.
        "[animelayer] Dan Da Dan - 01-12 / Dan Da Dan | Дандадан",
        "[rutracker] Dan Da Dan - 01-10 / Дандадан",
        "Dan Da Dan S01-S03 / Дандадан",
        "Dan Da Dan S02E05 / Дандадан",
        // И так понятно.
        "[SubsPlease] Dan Da Dan - 16 (1080p)",
        "[anidub] Dan Da Dan - 01-1170 / Дандадан",
        "Dan Da Dan S01E01-E12 / Дандадан (ТВ-1)",
        "[aniliberty] Dan Da Dan - 01-12 / Дандадан 2",
    ];
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    put(&s.db, "Дандадан", "Dan Da Dan", RELEASES);
    for query in [
        "t=tvsearch&q=Дандадан",
        "t=tv&q=Дандадан",
        "t=tvsearch",
        "t=search&q=Дандадан&cat=5070",
        "t=search&q=Дандадан&cat=5000,5070",
    ] {
        let got = titles(&get(&s, &format!("/torznab/api?{query}"), "x").await);
        assert_eq!(got.len(), marked.len(), "{query}");
        for (got, want) in got.iter().zip(marked) {
            assert!(got.starts_with(want), "{query}: {got} вместо {want}");
        }
    }
    // Кто ищет не сериалы, получает названия как есть.
    let plain: Vec<&str> = RELEASES.iter().map(|r| r.1).collect();
    for query in [
        "t=search&q=Дандадан",
        "t=search&q=Дандадан&cat=2000,5070",
        "t=movie&q=Дандадан",
    ] {
        let got = titles(&get(&s, &format!("/torznab/api?{query}"), "x").await);
        assert!(
            got.iter()
                .zip(&plain)
                .all(|(got, want)| got.starts_with(want)),
            "{query}: {got:?}"
        );
    }
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "torznab:\n  enrichTitles: false");
    put(&s.db, "Дандадан", "Dan Da Dan", RELEASES);
    let got = titles(&get(&s, "/torznab/api?t=tvsearch&q=Дандадан", "x").await);
    assert_eq!(got, plain);
}

/// Имя сериала — первое из оригинальных, а без оригинала — русское; раздача без
/// сезона и серий остаётся как есть, трекер слитой раздачи — первый.
#[tokio::test(flavor = "multi_thread")]
async fn the_mark_takes_the_first_name() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "mergeduplicates: true");
    let several = "Perfect World / Wanmei Shijie";
    put(
        &s.db,
        "Мир",
        several,
        &[
            (
                "a",
                "Мир / Perfect World / Wanmei Shijie — Серия 137",
                "anistar",
                "01",
            ),
            ("b", "Мир / Perfect World (2024) BDRip", "rutor", "02"),
            ("c", "Мир / Perfect World — Серия 137", "bitru", "01"),
        ],
    );
    put(
        &s.db,
        "Своя игра",
        "",
        &[
            ("d", "Своя игра [S01]", "rutor", "03"),
            // Кириллицы нет, но два имени Sonarr принимает за одно.
            ("e", "Own Game / Svoya Igra [S02]", "rutor", "04"),
        ],
    );
    let body = get(&s, "/torznab/api?t=tvsearch&q=Мир", "x").await;
    for want in [
        "<title>[anistar] Perfect World - 137 / Мир / Perfect World / Wanmei Shijie — Серия 137",
        "<title>Мир / Perfect World (2024) BDRip",
        r#"name="site" value="anistar, bitru""#,
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }
    let body = get(&s, "/torznab/api?t=tvsearch&q=Своя игра", "x").await;
    for want in [
        "<title>Своя игра S01 / Своя игра [S01]",
        "<title>Своя игра S02 / Own Game / Svoya Igra [S02]",
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }
}
