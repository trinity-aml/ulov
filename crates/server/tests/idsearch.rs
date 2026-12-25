//! Поиск по идентификатору (`imdbid=`, `tt…`, `kp…`, `tmdb…`) через
//! `Server::handle`. Вместо сервиса, который переводит идентификатор в названия,
//! — локальный сервер с короткими ответами в форме API v2.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use serde_json::{Value, json};
use ulov_filedb::tracks::TracksDb;
use ulov_filedb::{Bucket, Db, GoTime, Torrent, md5_hex, name_to_hash};
use ulov_server::{Request, Response, Server, VersionInfo};

/// Ответы сервиса по строке запроса (`imdb=tt0133093`), остальное — 404, и
/// запросы, которые к нему пришли.
#[derive(Default)]
struct Api {
    answers: Mutex<HashMap<String, (u16, String)>>,
    asked: Mutex<Vec<String>>,
}

impl Api {
    fn set(&self, query: &str, status: u16, body: impl ToString) {
        self.answers
            .lock()
            .unwrap()
            .insert(query.into(), (status, body.to_string()));
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

async fn answer(State(api): State<Arc<Api>>, uri: Uri, headers: HeaderMap) -> (StatusCode, String) {
    let query = uri.query().unwrap_or("").to_string();
    api.asked.lock().unwrap().push(query.clone());
    assert_eq!(uri.path(), "/v2/movies/search");
    assert_eq!(
        headers["authorization"],
        "Bearer 04941a9a3ca3ac16e2b4327347bbc1"
    );
    match api.answers.lock().unwrap().get(&query) {
        Some((status, body)) => (StatusCode::from_u16(*status).unwrap(), body.clone()),
        None => (StatusCode::NOT_FOUND, r#"{"error":"not found"}"#.into()),
    }
}

/// Сервер с пустой базой и поддельным сервисом названий.
async fn start(dir: &Path, yaml: &str) -> (Arc<Server>, Arc<Api>) {
    let api = Arc::new(Api::default());
    let app = axum::Router::new().fallback(answer).with_state(api.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (cfg, warnings) = ulov_config::parse(yaml);
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg.clone(), dir));
    let tracks = Arc::new(TracksDb::new(dir));
    let version = VersionInfo {
        version: "t".into(),
        git_sha: "t".into(),
        git_branch: "t".into(),
        build_date: "t".into(),
    };
    let s = Server::new(cfg, db, tracks, version);
    s.set_title_api(format!("http://{addr}"));
    (s, api)
}

fn title(name: &str, original: &str, year: i64, slug: &str, ids: Value) -> Value {
    json!({"data": {
        "name": name, "original_name": original, "alternative_name": null,
        "year": year, "ids": ids, "token": "x", "category": {"slug": slug, "name": "?"},
    }})
}

fn matrix() -> Value {
    title(
        "Матрица",
        "The Matrix",
        1999,
        "movie",
        json!({"kp": 301, "imdb": "TT0133093", "tmdb": 603}),
    )
}

/// Раздача с адресом `http://<трекер>.test/<id>`; новее та, что записана позже
/// по алфавиту `id`.
struct Row<'a> {
    id: &'a str,
    tracker: &'a str,
    name: &'a str,
    original: &'a str,
    year: i64,
    kind: &'a str,
}

fn record(r: &Row) -> Torrent {
    let url = format!("http://{}.test/{}", r.tracker, r.id);
    let day = 1 + r.id.bytes().next().unwrap() % 28;
    let Value::Object(t) = json!({
        "trackerName": r.tracker, "url": url,
        "title": format!("{} / {} ({}) {}", r.name, r.original, r.year, r.id),
        "name": r.name, "originalname": r.original, "relased": r.year,
        "types": [r.kind], "sid": 1, "pir": 0, "sizeName": "1 GB",
        "magnet": format!("magnet:?xt=urn:btih:{}00000000", md5_hex(&url)),
        "createTime": format!("2024-01-{day:02}T00:00:00Z"),
        "updateTime": format!("2024-01-{day:02}T00:00:00Z"),
    }) else {
        unreachable!()
    };
    t
}

fn put_record(db: &Db, t: Torrent) {
    let text = |k: &str| t[k].as_str().unwrap().to_string();
    let key = name_to_hash(&text("name"), &text("originalname"));
    let mut bucket: Bucket = db.open_read(&key).unwrap_or_default();
    bucket.insert(text("url"), Some(t.into()));
    db.save_bucket(&key, bucket, GoTime::now());
}

fn put(s: &Server, rows: &[(&str, &str, &str, &str, i64, &str)]) {
    for &(id, tracker, name, original, year, kind) in rows {
        put_record(
            &s.db,
            record(&Row {
                id,
                tracker,
                name,
                original,
                year,
                kind,
            }),
        );
    }
}

async fn get_with(s: &Arc<Server>, target: &str, headers: HeaderMap) -> Response {
    let req = Request::from_target(
        Method::GET,
        &format!("http://jacred.test{target}"),
        headers,
        Some("127.0.0.1".parse().unwrap()),
    )
    .unwrap();
    s.handle(req).await
}

async fn get(s: &Arc<Server>, target: &str) -> Response {
    let r = get_with(s, target, HeaderMap::new()).await;
    assert_eq!(r.status, 200, "{target}");
    r
}

/// `id` раздач ответа (конец адреса) по алфавиту, через пробел.
async fn found(s: &Arc<Server>, target: &str) -> String {
    let r = get(s, target).await;
    let body = String::from_utf8(r.body).unwrap();
    let urls: Vec<String> = if body.starts_with("<?xml") {
        body.split("<comments>")
            .skip(1)
            .map(|x| x.split('<').next().unwrap().to_string())
            .collect()
    } else {
        let v: Value = serde_json::from_str(&body).unwrap();
        v.get("Results")
            .unwrap_or(&v)
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                ["Details", "infoUrl", "url"]
                    .iter()
                    .find_map(|k| x[*k].as_str())
                    .unwrap()
                    .to_string()
            })
            .collect()
    };
    let mut ids: Vec<&str> = urls.iter().map(|u| u.rsplit('/').next().unwrap()).collect();
    ids.sort_unstable();
    ids.join(" ")
}

fn put_matrix(s: &Server) {
    put(
        s,
        &[
            ("bdrip", "kinozal", "Матрица", "The Matrix", 1999, "movie"),
            // Оригинал записан иначе — хватает русского названия, и наоборот.
            ("early", "rutor", "Матрица", "Matrix", 1998, "movie"),
            ("late", "rutor", "Матриця", "The Matrix", 2000, "multfilm"),
            ("noyear", "bitru", "Матрица", "The Matrix", 0, "movie"),
            // Другие фильмы с тем же именем и чужое имя с тем же началом.
            ("other", "rutor", "Матрица", "Matrix", 2001, "movie"),
            ("other2", "rutor", "Матрица", "Matrix", 1997, "movie"),
            (
                "sequel",
                "rutor",
                "Матрица 2",
                "The Matrix 2",
                1999,
                "movie",
            ),
            ("show", "rutor", "Матрица", "The Matrix", 1999, "serial"),
            ("sport", "rutor", "Матрица", "The Matrix", 1999, "sport"),
            ("docu", "rutor", "Матрица", "The Matrix", 1999, "documovie"),
            ("КПК", "rutor", "Матрица", "The Matrix", 1999, "movie"),
        ],
    );
}

#[tokio::test]
async fn a_film_by_its_imdb_id() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    api.set("imdb=tt0133093", 200, matrix());
    put_matrix(&s);

    let film = "bdrip docu early late noyear";
    for query in [
        "t=movie&imdbid=0133093",
        "t=movie&imdbid=tt0133093&limit=50",
        "t=movie&imdbid=TT0133093",
        "t=movie&imdbid=%22tt0133093%22",
        "t=movie&imdb_id=%270133093%27",
        "t=search&imdbId=0133093",
        "t=search&q=tt0133093",
        "t=search&q=0133093",
        "t=search&query=%22tt0133093%22&imdbid=0000001",
        "t=movie&imdbid=0133093&cat=",
    ] {
        assert_eq!(
            found(&s, &format!("/torznab/api?{query}")).await,
            film,
            "{query}"
        );
    }
    // Клиент сам выбрал категории: тип раздачи не сверяется.
    for query in [
        "t=movie&imdbid=0133093&cat=2000,2010",
        "t=movie&cat=2000&q=tt0133093",
    ] {
        assert_eq!(
            found(&s, &format!("/torznab/api?{query}")).await,
            "bdrip docu early late noyear show sport",
            "{query}"
        );
    }
    // Год клиента главнее года сервиса.
    assert_eq!(
        found(&s, "/torznab/api?t=movie&imdbid=0133093&year=2001").await,
        "late noyear other"
    );
    // Один фильм — один запрос к сервису.
    assert_eq!(api.asked(), ["imdb=tt0133093"]);
}

#[tokio::test]
async fn jackett_and_prowlarr_search_by_id_too() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    api.set("imdb=tt0133093", 200, matrix());
    put_matrix(&s);

    let film = "bdrip docu early late noyear";
    let any = "bdrip docu early late noyear show sport";
    for (target, want) in [
        ("/api/v2.0/indexers/all/results?Query=tt0133093", film),
        ("/api/v2.0/indexers/all/results?imdbid=0133093", film),
        (
            "/api/v2.0/indexers/all/results?Query=tt0133093&Category%5B%5D=2000",
            any,
        ),
        ("/api/v1/search?query=tt0133093", film),
        ("/api/v1/search?query=tt0133093&type=movie", film),
        (
            "/api/v1/search?type=movie&imdbid=0133093&categories=2000",
            any,
        ),
        ("/api/v1/indexer/1/newznab?t=movie&imdbid=0133093", film),
        // Фильтр по трекеру из пути.
        (
            "/api/v2.0/indexers/rutor/results?Query=tt0133093",
            "docu early late",
        ),
        (
            "/api/v2.0/indexers/kinozal/results/torznab/api?t=movie&imdbid=0133093&cat=2000",
            "bdrip",
        ),
        (
            "/api/v1/indexer/bitru/newznab?t=movie&imdbid=0133093",
            "noyear",
        ),
    ] {
        assert_eq!(found(&s, target).await, want, "{target}");
    }
    assert_eq!(api.asked(), ["imdb=tt0133093"]);
}

/// Обычный текст главнее `imdbid`, названия — главнее всего, а с непонятным
/// идентификатором выдача пуста. Сервис не нужен.
#[tokio::test]
async fn text_and_titles_beat_the_id() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    api.set("imdb=tt0133093", 200, matrix());
    put_matrix(&s);
    for (query, want) in [
        ("q=The+Matrix+2&imdbid=0133093", "sequel"),
        ("title_original=The+Matrix+2&imdbid=0133093", "sequel"),
        (
            "title=%D0%9C%D0%B0%D1%82%D1%80%D0%B8%D1%86%D1%8F&q=tt0133093",
            "late",
        ),
        ("tvdbid=81189", ""),
        ("imdbid=133093", ""),
    ] {
        let target = format!("/torznab/api?t=search&{query}");
        assert_eq!(found(&s, &target).await, want, "{query}");
    }
    assert_eq!(api.asked(), [""; 0]);
}

/// Поздние сезоны записаны годом своего выхода, поэтому у сериала год — только
/// нижняя граница.
#[tokio::test]
async fn a_series_keeps_later_seasons() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    // Год и номера строками, номер IMDb без `tt`: сервис их так не шлёт, но разбор
    // не должен от этого зависеть.
    let ids = json!({"kp": "404900", "imdb": "0903747", "tmdb": "1396"});
    let mut show = title("Во все тяжкие", "Breaking Bad", 0, "serial", ids);
    show["data"]["year"] = json!("2008");
    api.set("kp=404900", 200, show);
    let (ru, en) = ("Во все тяжкие", "Breaking Bad");
    put(
        &s,
        &[
            ("s0", "rutor", ru, en, 2007, "serial"),
            ("s1", "rutor", ru, en, 2008, "serial"),
            ("s5", "kinozal", ru, en, 2013, "multserial"),
            ("doc", "rutor", ru, en, 2010, "docuserial"),
            ("tv", "rutor", ru, en, 2010, "tvshow"),
            ("anime", "rutor", ru, en, 2010, "anime"),
            ("noyear", "rutor", ru, en, 0, "serial"),
            ("early", "rutor", ru, en, 2006, "serial"),
            ("film", "rutor", ru, en, 2019, "movie"),
            // Приставка — только у фильмов (аниме бывает и тем, и другим).
            (
                "spin",
                "rutor",
                "Мир: Во все тяжкие",
                "World: Breaking Bad",
                2008,
                "anime",
            ),
        ],
    );
    let seasons = "anime doc noyear s0 s1 s5 tv";
    assert_eq!(found(&s, "/torznab/api?t=search&q=kp404900").await, seasons);
    let q = "/torznab/api?t=tvsearch&imdbid=tt0903747";
    assert_eq!(found(&s, q).await, seasons);
    assert_eq!(
        found(&s, &format!("{q}&cat=5000,5070")).await,
        "anime doc film noyear s0 s1 s5 tv"
    );
    assert_eq!(found(&s, &format!("{q}&year=2013")).await, "noyear s5");
    // Тот же сериал по прочим идентификаторам из ответа.
    for id in ["kp404900", "tmdb1396", "tmdb:1396", "tt0903747"] {
        let q = format!("/torznab/api?t=search&q={id}");
        assert_eq!(found(&s, &q).await, seasons, "{id}");
    }
    assert_eq!(api.asked(), ["kp=404900"]);
}

/// kinozal пишет перед названием серию: «Джеймс Бонд 007: Голдфингер».
#[tokio::test]
async fn a_film_behind_a_franchise_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    let never = title(
        "Никогда не говори «никогда»",
        // Своя приставка сервиса: подходит только конец названия.
        "James Bond 04.5 - Never Say Never Again",
        1983,
        "movie",
        json!({}),
    );
    api.set("imdb=tt0086006", 200, never);
    let (ru, en) = ("Никогда не говори никогда", "Never Say Never Again");
    let with = |a: &str, b: &str| (format!("{a}: {ru}"), format!("{b}: {en}"));
    let bond = with("Джеймс Бонд 007", "James Bond 007");
    let agent = with("Тайный агент", "Secret Agent");
    let spies = with("Шпионы", "Spies");
    let dead = format!("Мертвые как я: {ru}");
    let tale = format!("Сказка {ru}");
    put(
        &s,
        &[
            ("4k", "kinozal", &bond.0, &bond.1, 1983, "movie"),
            ("cartoon", "kinozal", &bond.0, &bond.1, 1983, "multfilm"),
            ("plain", "rutor", ru, en, 1983, "movie"),
            // Полному совпадению хватает соседнего года, приставке — нет.
            ("plain84", "rutor", ru, en, 1984, "movie"),
            ("next", "rutor", &agent.0, &agent.1, 1984, "movie"),
            ("noyear", "rutor", &agent.0, &agent.1, 0, "movie"),
            ("series", "rutor", &spies.0, &spies.1, 1983, "serial"),
            (
                "ruonly",
                "rutor",
                &dead,
                "Dead Like Me: Life After Death",
                1983,
                "movie",
            ),
            (
                "nocolon",
                "rutor",
                &tale,
                "Tale Never Say Never Again",
                1983,
                "movie",
            ),
        ],
    );
    let q = "/torznab/api?t=movie&imdbid=0086006";
    assert_eq!(found(&s, q).await, "4k cartoon plain plain84");
    // С категориями тип не сверяется, но за приставкой — всё равно только фильмы.
    assert_eq!(
        found(&s, &format!("{q}&cat=2000")).await,
        "4k cartoon plain plain84"
    );
    // Год клиента не отменяет точного года приставки.
    assert_eq!(
        found(&s, &format!("{q}&year=1984")).await,
        "4k cartoon plain plain84"
    );
    assert_eq!(found(&s, &format!("{q}&year=1985")).await, "plain84");

    // «Исчезновение Элеанор Ригби: Она / …: Her» — другой фильм того же года.
    api.set(
        "imdb=tt1798709",
        200,
        title("Она", "Her", 2013, "movie", json!({})),
    );
    put(
        &s,
        &[
            ("her", "rutor", "Она", "Her", 2013, "movie"),
            (
                "rigby",
                "rutor",
                "Исчезновение Элеанор Ригби: Она",
                "The Disappearance of Eleanor Rigby: Her",
                2013,
                "movie",
            ),
        ],
    );
    assert_eq!(
        found(&s, "/torznab/api?t=movie&imdbid=1798709").await,
        "her"
    );

    // Название, которым кончается больше 50 бакетов, за приставкой не ищется.
    api.set(
        "imdb=tt0085542",
        200,
        title("Огонь и лёд", "Fire and Ice", 1983, "movie", json!({})),
    );
    put(
        &s,
        &[(
            "fire",
            "rutor",
            "Огонь и лёд",
            "Fire and Ice",
            1983,
            "movie",
        )],
    );
    for i in 0..51 {
        let (ru, en) = (
            format!("Серия {i}: Огонь и лёд"),
            format!("Series {i}: Fire and Ice"),
        );
        put(&s, &[(&format!("m{i}"), "rutor", &ru, &en, 1983, "movie")]);
    }
    assert_eq!(
        found(&s, "/torznab/api?t=movie&imdbid=0085542").await,
        "fire"
    );
}

#[tokio::test]
async fn the_alternative_name_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    let mut film = title(
        "Унесённые призраками",
        "Sen to Chihiro",
        2001,
        "anime",
        json!({}),
    );
    film["data"]["alternative_name"] = json!(" Spirited Away ");
    api.set("imdb=tt0245429", 200, film);
    put(
        &s,
        &[
            (
                "alt",
                "rutor",
                "Spirited Away",
                "Spirited Away",
                2001,
                "anime",
            ),
            (
                "alt2",
                "rutor",
                "Другое имя",
                "Spirited Away",
                2002,
                "movie",
            ),
            ("sen", "rutor", "Sen", "Sen to Chihiro", 2001, "multfilm"),
            (
                "ghibli",
                "rutor",
                "Гибли: Унесённые призраками",
                "Ghibli: Spirited Away",
                2001,
                "anime",
            ),
            // «anime» у сервиса — фильм: сериал и поздний год не подходят.
            (
                "show",
                "rutor",
                "Spirited Away",
                "Spirited Away",
                2001,
                "serial",
            ),
            (
                "late",
                "rutor",
                "Spirited Away",
                "Spirited Away",
                2010,
                "anime",
            ),
        ],
    );
    assert_eq!(
        found(&s, "/torznab/api?t=movie&imdbid=0245429").await,
        "alt alt2 ghibli sen"
    );
}

/// Вид: «anime-serial» — сериал, неизвестная категория — без сверки типа, а из
/// адреса themoviedb.org вид берётся, когда сервис его не назвал.
#[tokio::test]
async fn the_kind_comes_from_the_service_or_the_tmdb_address() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    let (ru, en) = ("Название", "Title");
    put(
        &s,
        &[
            ("film", "rutor", ru, en, 2020, "movie"),
            ("later", "rutor", ru, en, 2024, "serial"),
        ],
    );
    let search = |slug: &'static str, id: i64, q: &'static str| {
        api.set(
            &format!("tmdb={id}"),
            200,
            title(ru, en, 2020, slug, json!({})),
        );
        let s = s.clone();
        async move { found(&s, &format!("/torznab/api?t=search&q={q}")).await }
    };
    assert_eq!(search("anime-serial", 1, "tmdb1").await, "later");
    assert_eq!(search("tv-show", 2, "tmdb2").await, "later");
    assert_eq!(search("movie", 3, "tmdb3").await, "film");
    assert_eq!(search("", 4, "tmdb4").await, "film");
    let tv = "https://www.themoviedb.org/tv/5-title";
    assert_eq!(search("", 5, tv).await, "later");
    // Второй раз — из кэша, и без вида из адреса это снова не сериал.
    assert_eq!(search("", 5, "tmdb5").await, "film");
    let film = "https://www.themoviedb.org/movie/6?language=ru";
    assert_eq!(search("serial", 6, film).await, "later");
    assert_eq!(
        api.asked(),
        ["tmdb=1", "tmdb=2", "tmdb=3", "tmdb=4", "tmdb=5", "tmdb=6"]
    );
    // Раздач нет — запасных запросов тоже: год из хвоста текста (2020) нашёл бы
    // другой фильм с тем же названием.
    api.set("tmdb=7", 200, title(ru, en, 2010, "movie", json!({})));
    let q = "/torznab/api?t=search&q=https://www.themoviedb.org/movie/7+2020";
    assert_eq!(found(&s, q).await, "");
}

/// Сервис не ответил или не знает идентификатора: выдача пуста — не поиск по
/// тексту «tt…» — и нигде не запоминается.
#[tokio::test]
async fn failures_are_empty_and_not_cached() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    put_matrix(&s);
    put(
        &s,
        &[("text", "rutor", "tt0133093", "tt0133093", 1999, "movie")],
    );
    let targets = [
        "/torznab/api?t=movie&imdbid=0133093",
        "/torznab/api?t=search&q=tt0133093",
        "/api/v2.0/indexers/all/results?Query=tt0133093",
        "/api/v1/search?query=tt0133093",
        "/api/v1.0/torrents?search=tt0133093",
    ];
    let answers = [
        (500, "oops".to_string()),
        (500, matrix().to_string()),
        (404, r#"{"message":"not found"}"#.into()),
        (200, "<html>maintenance</html>".into()),
        (200, matrix().to_string()[..60].into()),
        (200, r#"{"data":null}"#.into()),
        (200, r#"{"data":[]}"#.into()),
        (200, "[]".into()),
        (200, r#"{"data":{"name":" ","original_name":null}}"#.into()),
        (200, r#"{"data":{"name":5,"original_name":{}}}"#.into()),
        (201, String::new()),
    ];
    for (status, body) in &answers {
        api.set("imdb=tt0133093", *status, body);
        for target in targets {
            assert_eq!(found(&s, target).await, "", "{status} {body}: {target}");
        }
        assert_eq!(api.asked(), ["imdb=tt0133093"; 5], "{status} {body}");
    }
    let empty = get(&s, targets[2]).await;
    assert_eq!(empty.body, br#"{"Results":[],"jacred":true}"#);
    assert_eq!(get(&s, targets[3]).await.body, b"[]");
    api.asked();

    api.set("imdb=tt0133093", 200, matrix());
    for target in targets {
        assert_ne!(found(&s, target).await, "", "{target}");
        // Удачный ответ — уже из кэша.
        let again = get(&s, target).await;
        assert_eq!(again.header_value("X-Cache"), Some("HIT"), "{target}");
    }
    assert_eq!(api.asked(), ["imdb=tt0133093"]);
}

/// Дубли, `apikey=rus`, отключённые трекеры и клиент NUM — как у обычного поиска.
#[tokio::test]
async fn the_rest_is_like_any_jackett_search() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "disable_trackers:\n  - bitru\n").await;
    api.set("imdb=tt0133093", 200, matrix());
    let base = |id, tracker| {
        record(&Row {
            id,
            tracker,
            name: "Матрица",
            original: "The Matrix",
            year: 1999,
            kind: "movie",
        })
    };
    let first = base("b", "kinozal");
    let mut twin = base("a", "rutor");
    twin.insert("magnet".into(), first["magnet"].clone());
    let mut russian = base("c", "rutor");
    russian.insert("languages".into(), json!(["rus"]));
    for t in [first, twin, russian, base("d", "bitru")] {
        put_record(&s.db, t);
    }
    let q = "/api/v2.0/indexers/all/results?Query=tt0133093";
    let body: Value = serde_json::from_slice(&get(&s, q).await.body).unwrap();
    let rows: Vec<(&str, &str)> = body["Results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["Details"].as_str().unwrap(),
                r["Tracker"].as_str().unwrap(),
            )
        })
        .collect();
    // Новые — первыми.
    assert_eq!(
        rows,
        [
            ("http://rutor.test/c", "rutor"),
            ("http://kinozal.test/b", "kinozal, rutor")
        ]
    );
    assert_eq!(found(&s, &format!("{q}&apikey=rus")).await, "c");

    let mut num = HeaderMap::new();
    num.insert("User-Agent", HeaderValue::from_static("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/106.0.0.0 Safari/537.36"));
    let r = get_with(&s, &format!("{q}&num=1"), num).await;
    let body: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(body["Results"][0]["info"], Value::Null);
}

/// `/api/v1.0/torrents` ищет, как раньше, — по части обоих названий, без года и
/// типа, — но знает и TMDB, и идентификаторы заглавными.
#[tokio::test]
async fn torrents_accept_tmdb_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    api.set("tmdb=603", 200, matrix());
    api.set("kp=301", 200, matrix());
    let mut nameless = matrix();
    nameless["data"]["name"] = json!(null);
    api.set("imdb=tt0000001", 200, nameless);
    put_matrix(&s);
    let by_text = found(
        &s,
        "/api/v1.0/torrents?search=The+Matrix&altname=%D0%9C%D0%B0%D1%82%D1%80%D0%B8%D1%86%D0%B0",
    )
    .await;
    assert!(
        by_text.contains("sequel") && by_text.contains("show"),
        "{by_text}"
    );
    assert_eq!(api.asked(), [""; 0]);
    for id in [
        "tmdb603",
        "TMDB:603",
        "https%3A%2F%2Fwww.themoviedb.org%2Fmovie%2F603-the-matrix",
        "KP301",
        "tt0133093",
    ] {
        let target = format!("/api/v1.0/torrents?search={id}");
        assert_eq!(found(&s, &target).await, by_text, "{id}");
    }
    assert_eq!(api.asked(), ["tmdb=603"]);
    // Без русского названия остаётся `altname` клиента.
    assert_eq!(
        found(&s, "/api/v1.0/torrents?search=tt0000001&exact=true&altname=%D0%9C%D0%B0%D1%82%D1%80%D0%B8%D1%86%D1%8F").await,
        "bdrip docu late noyear show sport КПК"
    );
    // Номер IMDb без `tt` и кавычки здесь — обычный текст, как в Go.
    assert_eq!(found(&s, "/api/v1.0/torrents?search=0133093").await, "");
    assert_eq!(api.asked(), ["imdb=tt0000001"]);
}

#[tokio::test]
async fn caps_advertise_imdbid() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, _) = start(tmp.path(), "").await;
    let body = String::from_utf8(get(&s, "/torznab/api?t=caps").await.body).unwrap();
    for line in [
        r#"<search available="yes" supportedParams="q,imdbid"/>"#,
        r#"<tv-search available="yes" supportedParams="q,imdbid,season,ep"/>"#,
        r#"<movie-search available="yes" supportedParams="q,imdbid"/>"#,
    ] {
        assert!(body.contains(line), "{line}: {body}");
    }
    assert!(!body.contains("tvdbid"));
}

/// `season` и `ep` отбирают и выдачу, найденную по идентификатору: Sonarr шлёт
/// их вместе с `imdbid`.
#[tokio::test(flavor = "multi_thread")]
async fn season_and_episode_narrow_an_id_search() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    let ids = json!({"imdb": "tt0285403"});
    api.set(
        "imdb=tt0285403",
        200,
        title("Клиника", "Scrubs", 2001, "serial", ids),
    );
    // Последняя часть адреса — ещё и конец названия.
    let row = |id, year| (id, "rutor", "Клиника", "Scrubs", year, "serial");
    let rows = [
        row("s01e03", 2001),
        row("s01e04", 2001),
        row("s08", 2009),
        row("webrip", 2005),
    ];
    put(&s, &rows);
    for path in [
        "/torznab/api?t=tvsearch&",
        "/api/v2.0/indexers/all/results?",
        "/api/v1/search?",
    ] {
        for (query, want) in [
            ("", "s01e03 s01e04 s08 webrip"),
            ("&season=1", "s01e03 s01e04"),
            ("&season=1&ep=3", "s01e03"),
            ("&season=8&ep=3", "s08"),
            ("&season=2", ""),
        ] {
            let url = format!("{path}imdbid=tt0285403{query}");
            assert_eq!(found(&s, &url).await, want, "{url}");
        }
    }
}

/// Номер IMDb возвращается в каждой строке, как у Jackett: по нему Sonarr узнаёт
/// сериал, название которого не разобрал. В обычном поиске его нет.
#[tokio::test]
async fn items_carry_the_imdb_id() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    api.set("imdb=tt0133093", 200, matrix());
    api.set("kp=301", 200, matrix());
    put_matrix(&s);
    for (query, want) in [
        ("imdbid=0133093", true),
        // Спросили по Кинопоиску, номер IMDb назвал сервис.
        ("q=kp301", true),
        ("q=The+Matrix", false),
    ] {
        let r = get(&s, &format!("/torznab/api?t=movie&{query}")).await;
        let body = String::from_utf8(r.body).unwrap();
        let items = body.matches("<item>").count();
        assert!(items > 0, "{query}");
        for attr in [
            r#"<torznab:attr name="imdb" value="0133093"/>"#,
            r#"<torznab:attr name="imdbid" value="tt0133093"/>"#,
        ] {
            let n = if want { items } else { 0 };
            assert_eq!(body.matches(attr).count(), n, "{query}: {attr}");
        }
        assert_eq!(
            body.matches("imdb").count(),
            if want { 2 * items } else { 0 }
        );
    }
}

/// Номер в ответе — тот, что в запросе, даже если сервис знает фильм под другим.
#[tokio::test]
async fn the_requested_imdb_id_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    api.set("imdb=tt9999999", 200, matrix());
    put_matrix(&s);
    let r = get(&s, "/torznab/api?t=movie&imdbid=9999999").await;
    let body = String::from_utf8(r.body).unwrap();
    assert!(
        body.contains(r#"name="imdbid" value="tt9999999""#),
        "{body}"
    );
    assert!(!body.contains("0133093"));
}

fn put_dandadan(s: &Server) {
    let row = |id, year| Row {
        id,
        tracker: "rutor",
        name: "Дандадан",
        original: "Dan Da Dan",
        year,
        kind: "anime",
    };
    for (id, year, title) in [
        ("first", 2024, "Дандадан / Dan Da Dan [1-12 из 12]"),
        ("early", 2024, "Дандадан / Dan Da Dan [1-4 из 12]"),
        ("second", 2025, "Дандадан / Dan Da Dan [02x01-04 из 12]"),
        ("pack", 2024, "Дандадан / Dan Da Dan [S01]"),
        ("film", 2024, "Дандадан / Dan Da Dan (2024) BDRip"),
    ] {
        let mut t = record(&row(id, year));
        t.insert("title".into(), title.into());
        put_record(&s.db, t);
    }
}

/// Аниме Sonarr ищет сквозным номером серии: `imdbid=…&q=05`. Номер — не текст.
#[tokio::test]
async fn an_episode_number_narrows_an_anime_search() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    let show = title("Дандадан", "Dan Da Dan", 2024, "anime-serial", json!({}));
    api.set("imdb=tt30217403", 200, show);
    put_dandadan(&s);
    // Чужая раздача с этим числом в названии — её и находил поиск текста «05».
    put_record(
        &s.db,
        record(&Row {
            id: "other",
            tracker: "rutor",
            name: "Без лица 05",
            original: "Face Off 05",
            year: 2014,
            kind: "anime",
        }),
    );
    let all = "early film first pack second";
    for (query, want) in [
        ("t=tvsearch&imdbid=tt30217403&q=05", "first pack second"),
        (
            "t=TV&imdbid=tt30217403&q=%2204%22",
            "early first pack second",
        ),
        ("t=tvsearch&imdbid=tt30217403&q=1127", "pack second"),
        ("t=tvsearch&imdbid=tt30217403", all),
        // Не номер серии — обычный текст.
        ("t=tvsearch&imdbid=tt30217403&q=0", ""),
        ("t=tvsearch&imdbid=tt30217403&q=00005", ""),
        ("t=search&imdbid=tt30217403&q=05", "other"),
        ("t=tvsearch&q=05", "other"),
        ("t=tvsearch&imdbid=tt30217403&q=05&query=Face+Off", "other"),
        // Без идентификатора — текстом, и только в категории аниме.
        ("t=search&cat=5070&q=Dan+Da+Dan+05", "first pack second"),
        (
            "t=tvsearch&cat=5070&q=Dan+Da+Dan++04",
            "early first pack second",
        ),
        ("t=search&cat=5000,5070&q=Dan+Da+Dan+05", ""),
        ("t=search&q=Dan+Da+Dan+05", ""),
        ("t=search&cat=5070&q=Dan+Da+Dan+5", ""),
        ("t=search&cat=5070&q=Dan+Da+Dan", all),
        // Нашлось и так — номер не отрезается.
        ("t=search&cat=5070&q=Face+Off+05", "other"),
    ] {
        let target = format!("/torznab/api?{query}");
        assert_eq!(found(&s, &target).await, want, "{query}");
    }
}

/// Первый сезон, вышедший намного позже начала сериала, — другой сериал с тем же
/// именем. Поздние сезоны и пачки остаются.
#[tokio::test]
async fn a_revival_is_another_series() {
    let tmp = tempfile::tempdir().unwrap();
    let (s, api) = start(tmp.path(), "").await;
    let scrubs = title("Клиника", "Scrubs", 2001, "serial", json!({}));
    api.set("imdb=tt0285403", 200, scrubs);
    let revival = title("Клиника", "Scrubs", 2026, "serial", json!({}));
    api.set("imdb=tt1000000", 200, revival);
    // Год сериала неизвестен — сравнивать не с чем.
    let undated = title("Клиника", "Scrubs", 0, "serial", json!({}));
    api.set("imdb=tt2000000", 200, undated);
    for (id, year, seasons) in [
        ("a-first", 2001, "[S01]"),
        ("b-next-year", 2002, "[S01]"),
        ("c-revival", 2026, "[S01]"),
        ("c-two-years", 2003, "[S01]"),
        ("d-ninth", 2009, "[S09]"),
        ("e-pack", 2009, "[S01-S09]"),
        ("f-unknown", 2026, ""),
    ] {
        let mut t = record(&Row {
            id,
            tracker: "rutor",
            name: "Клиника",
            original: "Scrubs",
            year,
            kind: "serial",
        });
        t.insert(
            "title".into(),
            format!("Клиника / Scrubs {seasons} ({year})").into(),
        );
        put_record(&s.db, t);
    }
    for (query, want) in [
        (
            "imdbid=0285403",
            "a-first b-next-year d-ninth e-pack f-unknown",
        ),
        ("imdbid=0285403&season=1", "a-first b-next-year e-pack"),
        // Год клиента — год сезона, а не сериала.
        ("imdbid=0285403&year=2009", "d-ninth e-pack f-unknown"),
        ("imdbid=0285403&year=2025", "f-unknown"),
        ("imdbid=1000000", "c-revival f-unknown"),
        (
            "imdbid=2000000",
            "a-first b-next-year c-revival c-two-years d-ninth e-pack f-unknown",
        ),
    ] {
        let target = format!("/torznab/api?t=tvsearch&{query}");
        assert_eq!(found(&s, &target).await, want, "{query}");
    }
}
