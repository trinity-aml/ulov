//! Лента новых раздач Torznab: запрос без текста и идентификатора. У Go она
//! пуста, эталона нет: запросы идут через `Server::handle` к синтетической базе.
//! Radarr, Sonarr и Prowlarr индексатор с пустой лентой не добавляют и берут из
//! неё новинки (RSS).

use std::path::Path;
use std::sync::Arc;

use axum::http::{HeaderMap, Method};
use serde_json::{Value, json};
use ulov_filedb::tracks::TracksDb;
use ulov_filedb::{Bucket, Db, gotime, md5_hex, name_to_hash};
use ulov_server::{Request, Server, VersionInfo};

fn server(dir: &Path, yaml: &str) -> Arc<Server> {
    let (cfg, warnings) = ulov_config::parse(yaml);
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg.clone(), dir));
    let version = VersionInfo {
        version: "t".into(),
        git_sha: "t".into(),
        git_branch: "t".into(),
        build_date: "t".into(),
    };
    Server::new(cfg, db, Arc::new(TracksDb::new(dir)), version)
}

/// Раздача в своём бакете: `id`, трекер, типы, минута обновления, поправки полей.
fn put(s: &Server, id: &str, tracker: &str, types: &[&str], minute: u32, extra: Value) {
    let updated = format!("2024-05-01T10:{minute:02}:00Z");
    let url = format!("http://{tracker}.test/{id}");
    let mut t = json!({
        "trackerName": tracker, "url": url, "title": format!("Имя {id}"),
        "name": id, "originalname": id, "types": types, "sid": 1, "pir": 0, "relased": 2024,
        // День раздачи на трекере порядку ленты не соответствует.
        "createTime": format!("2024-04-{:02}T00:00:00Z", 28 - minute % 28),
        "updateTime": updated, "sizeName": "1 GB",
        "magnet": format!("magnet:?xt=urn:btih:{}00000000", md5_hex(id)),
    });
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    let Value::Object(t) = t else { unreachable!() };
    let key = name_to_hash(
        t["name"].as_str().unwrap(),
        t["originalname"].as_str().unwrap(),
    );
    let at = gotime::parse_rfc3339_strict(t["updateTime"].as_str().unwrap()).unwrap();
    let mut bucket: Bucket = s.db.open_read(&key).unwrap_or_default();
    bucket.insert(url, Some(t.into()));
    s.db.save_bucket(&key, bucket, at);
}

async fn body(s: &Arc<Server>, target: &str) -> String {
    let local = Some("127.0.0.1".parse().unwrap());
    let req = Request::from_target(Method::GET, target, HeaderMap::new(), local).unwrap();
    let r = s.handle(req).await;
    assert_eq!(r.status, 200, "{target}");
    String::from_utf8(r.body).unwrap()
}

/// Раздачи ленты по порядку (конец адреса) и `total`.
async fn feed(s: &Arc<Server>, target: &str) -> (String, usize) {
    let body = body(s, target).await;
    let after = |at: &str| {
        body.split(at)
            .skip(1)
            .map(|x| x.split(['<', '"']).next().unwrap())
            .collect::<Vec<_>>()
    };
    let ids: Vec<&str> = after("<comments>")
        .into_iter()
        .map(|u| u.rsplit('/').next().unwrap())
        .collect();
    (ids.join(" "), after(" total=\"")[0].parse().unwrap())
}

fn fill(s: &Server) {
    let none = || json!({});
    put(s, "film", "rutor", &["movie"], 1, none());
    put(s, "cartoon", "rutor", &["multfilm"], 2, none());
    put(s, "docufilm", "rutor", &["documovie"], 3, none());
    put(s, "show", "kinozal", &["serial"], 4, none());
    put(s, "toons", "kinozal", &["multserial"], 5, none());
    put(s, "docushow", "kinozal", &["docuserial"], 6, none());
    put(s, "tv", "kinozal", &["tvshow"], 7, none());
    put(s, "sport", "rutor", &["sport"], 8, none());
    put(
        s,
        "anime",
        "anidub",
        &["anime"],
        9,
        json!({"title": "Аниме [1-12 из 12]"}),
    );
    put(
        s,
        "animefilm",
        "anidub",
        &["anime"],
        10,
        json!({"title": "Аниме (2024)"}),
    );
    // Не попадают никуда: без типов, для КПК, без magnet и с негодным magnet.
    put(s, "untyped", "rutor", &[], 11, none());
    put(
        s,
        "pda",
        "rutor",
        &["movie"],
        12,
        json!({"title": "Фильм КПК"}),
    );
    put(
        s,
        "nomagnet",
        "rutor",
        &["movie"],
        13,
        json!({"magnet": ""}),
    );
    put(
        s,
        "badmagnet",
        "rutor",
        &["movie"],
        14,
        json!({"magnet": "magnet:?dn=x"}),
    );
}

const ALL: &str = "animefilm anime sport tv docushow toons show docufilm cartoon film";

/// Новые первыми — по `updateTime`, и он же в `pubDate`: по нему клиент решает,
/// листать ли дальше.
#[tokio::test]
async fn newest_first_in_the_requested_categories() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    assert_eq!(
        feed(&s, "/torznab/api?t=tvsearch").await,
        (String::new(), 0)
    );
    fill(&s);
    let films = "animefilm docufilm cartoon film";
    let shows = "animefilm anime tv docushow toons show";
    for (query, want) in [
        ("", ALL),
        ("?t=search&extended=1", ALL),
        ("?t=search&q=&cat=", ALL),
        ("?t=search&cat=x", ALL),
        ("?t=movie", films),
        ("?t=moviesearch", films),
        // Так спрашивают Radarr и Sonarr.
        (
            "?t=movie&cat=2000,2010,2030,2040&extended=1&offset=0&limit=100",
            films,
        ),
        ("?t=tvsearch&cat=5030,5040,5070&offset=0&limit=100", shows),
        ("?t=TV", shows),
        ("?t=search&cat=2000", films),
        ("?t=search&category=5000", shows),
        ("?t=search&cat=2040", films),
        ("?t=search&cat=5040", shows),
        ("?t=search&cat=5070", "animefilm anime"),
        ("?t=search&cat=5080", "docushow docufilm"),
        ("?t=search&cat=5060", "sport"),
        ("?t=search&cat=5060,+5080", "sport docushow docufilm"),
        ("?t=movie&cat=5080", "docufilm"),
        ("?t=search&cat=3000", ""),
        ("?t=search&cat=100000", ""),
        // Поиск, которого сервер не понял, — не лента.
        ("?t=tvsearch&tvdbid=81189", ""),
        ("?t=tvsearch&TmdbId=1", ""),
        ("?t=tvsearch&season=1&ep=2", ""),
        ("?t=tvsearch&tvdbid=", shows),
        ("?t=music", ""),
        ("?t=book&author=x", ""),
    ] {
        let (ids, total) = feed(&s, &format!("/torznab/api{query}")).await;
        assert_eq!(ids, want, "{query}");
        assert_eq!(total, want.split_whitespace().count(), "{query}");
    }
    let body = body(&s, "/torznab/api?t=search&cat=5060").await;
    assert!(
        body.contains("<pubDate>Wed, 01 May 2024 10:08:00 GMT</pubDate>"),
        "{body}"
    );
}

/// Трекер — из пути, как у поиска; страница — по `offset` и `limit`, а по
/// `total` видно, что есть следующая.
#[tokio::test]
async fn one_tracker_and_pages() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    fill(&s);
    let rutor = "sport docufilm cartoon film";
    for (path, want) in [
        ("/api/v2.0/indexers/RuTor/results/torznab/api", rutor),
        ("/api/v2.0/indexers/all/results/torznab/api", ALL),
        ("/api/v1/indexer/1/newznab", ALL),
        ("/api/v2.0/indexers/toloka/results/torznab/api", ""),
    ] {
        assert_eq!(feed(&s, path).await.0, want, "{path}");
    }
    for (query, want, total) in [
        ("limit=3", "animefilm anime sport", 4),
        ("offset=3&limit=3", "tv docushow toons", 7),
        ("offset=8&limit=3", "cartoon film", 10),
        ("offset=10&limit=3", "", 10),
        ("offset=9223372036854775807", "", 10),
        ("offset=-5&limit=-1", ALL, 10),
    ] {
        let got = feed(&s, &format!("/torznab/api?t=search&{query}")).await;
        assert_eq!(got, (want.into(), total), "{query}");
    }
}

/// Дубли трекеров слиты и считаются за одну раздачу; настройки трекеров и
/// `apikey=rus` действуют, как в поиске.
#[tokio::test]
async fn duplicates_and_settings_are_like_in_search() {
    let rows = |s: &Server| {
        let same = |id: &str| {
            json!({"magnet": format!("magnet:?xt=urn:btih:{}", "a".repeat(40)),
            "name": "Дубль", "originalname": id})
        };
        put(
            s,
            "one",
            "rutor",
            &["movie"],
            1,
            json!({"languages": ["rus"]}),
        );
        put(s, "two", "kinozal", &["movie"], 2, same("two"));
        put(s, "three", "rutor", &["movie"], 3, same("three"));
        put(
            s,
            "four",
            "bitru",
            &["movie"],
            4,
            json!({"languages": ["ukr"]}),
        );
    };
    for (yaml, query, want) in [
        ("", "", "four three one"),
        // Слитая раздача — одна: страница из двух строк, а не из одной.
        ("", "&limit=2", "four three"),
        ("mergeduplicates: false", "", "four three two one"),
        ("disable_trackers:\n  - BITRU", "", "three one"),
        ("synctrackers:\n  - rutor", "", "three one"),
        ("", "&apikey=rus", "one"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let s = server(tmp.path(), yaml);
        rows(&s);
        let got = feed(&s, &format!("/torznab/api?t=movie{query}")).await.0;
        assert_eq!(got, want, "{yaml} {query}");
    }
}

/// Новинки выключенного трекера места на странице не занимают.
#[tokio::test]
async fn disabled_trackers_take_no_place() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "disable_trackers:\n  - bitru");
    for (id, tracker, minute) in [
        ("one", "rutor", 1),
        ("two", "rutor", 2),
        ("off", "bitru", 3),
        ("off2", "bitru", 4),
        ("off3", "bitru", 5),
    ] {
        put(&s, id, tracker, &["movie"], minute, json!({}));
    }
    let got = feed(&s, "/torznab/api?t=search&limit=1").await;
    assert_eq!(got, ("two".into(), 2));
}
