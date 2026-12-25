//! Разбор ответов API и обходы против поддельного `api.php`: он сортирует, режет окно
//! по датам и листает, как настоящий (замер 2026-12-25).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use ulov_config::Config;
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Bucket;

use super::*;
use crate::pauses::PauseLog;

const HOST: &str = "https://bitru.test";

/// Раздача, как её отдаёт API: числа строками, лишние поля есть.
fn api_item(id: i64, added: i64, category: &str, name: &str, original: &str) -> Value {
    json!({
        "torrent": {
            "id": id.to_string(),
            "file": format!("https://bitru.org/api.php?download={id}"),
            "size": "4954281561", "added": added, "status": "new",
            "seeders": "2", "leechers": "1", "last_seeder": 1_781_856_331
        },
        "info": {"name": name, "year": "2024", "country": ["gb"], "description": "…"},
        "template": {
            "category": category, "section": "Зарубежные", "subsection": ["Драма"],
            "orig_name": if original.is_empty() { Value::Null } else { original.into() },
            "other": null, "translation_author": null,
            "video": {"quality": "WEB-DL", "resolution": "1920x1080", "codec": "H.264 (AVC)"}
        }
    })
}

fn one(v: &Value) -> Option<Torrent> {
    parse_item(HOST, v, GoTime::from_unix(1_800_000_000, 0)).map(|i| i.record)
}

#[test]
fn a_record_from_the_api() {
    let mut v = api_item(
        713_230,
        1_775_607_271,
        "serial",
        "Голубые  огни 2 сезон (1-6 из 6)",
        "Blue Lights",
    );
    v["template"]["other"] = "СТ &amp; &quot;HDR&quot;".into();
    v["template"]["translation_author"] = "LostFilm, HDRezka".into();
    assert_eq!(
        Value::Object(one(&v).unwrap()),
        json!({
            "trackerName": "bitru",
            "types": ["serial"],
            "url": "https://bitru.test/details.php?id=713230",
            "title": "Голубые огни 2 сезон (1-6 из 6) / Blue Lights (2024) WEB-DL 1080p | AVC | СТ & \"HDR\" @ LostFilm, HDRezka",
            "name": "Голубые огни", "originalname": "Blue Lights",
            "_sn": "голубыеогни", "_so": "bluelights",
            "sid": 2, "pir": 1, "size": 4_954_281_561_i64, "sizeName": "4.61 ГБ",
            "relased": 2024,
            "createTime": "2026-04-08T00:14:31Z",
            "updateTime": "2027-01-15T08:00:00Z",
        })
    );

    // Передача: сезон из имени уходит, как у сериала, оригинал — внутри имени.
    let mut show = api_item(5, T0, "video", "Шоу Воли / Volya 4 сезон (43 выпуск)", "");
    show["template"]["subsection"] = json!(["Документальный", "Шоу"]);
    let show = one(&show).unwrap();
    assert_eq!(show["types"], json!(["docuserial", "tvshow"]));
    assert_eq!(
        (&show["name"], &show["originalname"]),
        (&"Шоу Воли".into(), &"Volya".into())
    );
    assert_eq!(
        show["title"],
        "Шоу Воли / Volya 4 сезон (43 выпуск) (2024) WEB-DL 1080p | AVC"
    );

    // У фильма «сезон» — часть имени.
    let film = one(&api_item(6, T0, "movie", "Охота 2 сезон", "")).unwrap();
    assert_eq!(film["name"], "Охота 2 сезон");

    // Чужие разделы, без номера, времени и имени; пустой элемент.
    let with = |path: &str, to: Value| {
        let mut v = v.clone();
        *v.pointer_mut(path).unwrap() = to;
        one(&v)
    };
    assert_eq!(with("/template/category", "music".into()), None);
    assert_eq!(with("/torrent/id", "0".into()), None);
    assert_eq!(with("/torrent/added", Value::Null), None);
    let unnamed = with("/info/name", " ".into()).unwrap();
    assert_eq!(unnamed["name"], "Blue Lights");
    assert!(as_string(unnamed.get("title")).starts_with("Blue Lights (2024) "));
    assert_eq!(one(&api_item(1, 1, "movie", " ", "")), None);
    assert_eq!(one(&Value::Null), None);
    // Раздел в другом регистре, номер числом, годы диапазоном.
    assert!(with("/template/category", "Movie".into()).is_some());
    assert!(with("/torrent/id", 7.into()).is_some());
    let ranged = with("/info/year", "2025-2026".into()).unwrap();
    assert_eq!(ranged["relased"], 2025);
    assert!(as_string(ranged.get("title")).contains(" (2025-2026) "));
    assert!(
        !with("/info/year", Value::Null)
            .unwrap()
            .contains_key("relased")
    );
}

/// Без пустых частей сайт не ставит и разделителей.
#[test]
fn titles_have_only_known_parts() {
    let title = |quality: &str, resolution: &str, codec: &str, original: &str, year: &str| {
        let video = json!({"quality": quality, "resolution": resolution, "codec": codec});
        super::title("Имя", original, year, &json!({ "video": video }))
    };
    assert_eq!(title("", "", "", "", ""), "Имя");
    assert_eq!(
        title("DVDRip", "720х400", "XviD", "", "1999"),
        "Имя (1999) DVDRip"
    );
    assert_eq!(
        title("BDRemux", "3840х2160", "H.265 (HEVC)", "Name", "2000"),
        "Имя / Name (2000) BDRemux 2160p | HEVC"
    );
    assert_eq!(super::title("Имя", "", "", &Value::Null), "Имя");
}

#[test]
fn resolutions_and_codecs() {
    for (raw, want) in [
        ("3840x1632", "2160p"),
        ("2880x2160", "2160p"),
        ("2999x1999", "1080p"),
        ("1920х804", "1080p"),
        ("1440Х1080", "1080p"),
        ("1799 x 999", "720p"),
        ("1280*536", "720p"),
        ("960×720", "720p"),
        ("1199x719", ""),
        ("720x400", ""),
        ("1080p", ""),
        ("", ""),
    ] {
        assert_eq!(resolution(raw), want, "{raw}");
    }
    for (raw, want) in [
        ("H.264 (AVC)", "AVC"),
        ("H.265 (HEVC)", "HEVC"),
        ("AV1", "AV1"),
        ("MPEG-2", ""),
        ("XviD", ""),
    ] {
        assert_eq!(codec(raw), want, "{raw}");
    }
}

/// Ключ не зависит от сезона, серий и того, сколько у раздачи названий.
#[test]
fn names_make_a_stable_key() {
    for (name, original, serial, want) in [
        ("Имя", "Name", false, ("Имя", "Name")),
        ("Имя", "", false, ("Имя", "Имя")),
        // Два оригинала: сайт пишет их подряд, для ключа берётся последний.
        (
            "Любовное настроение",
            "Fa yeung / In The Mood",
            false,
            ("Любовное настроение", "In The Mood"),
        ),
        ("Имя / Второе", "", false, ("Имя", "Второе")),
        ("Имя (Режиссёрская) [x]", "Name | y", false, ("Имя", "Name")),
        (
            "(500) дней лета",
            "[REC]",
            false,
            ("(500) дней лета", "[REC]"),
        ),
        (
            "Страна пожаров 4 сезон (1-15 из 20)",
            "Fire Country",
            true,
            ("Страна пожаров", "Fire Country"),
        ),
        ("Имя 1-3 сезон", "", true, ("Имя", "Имя")),
        ("Имя 1, 2 сезон (1-8)", "", true, ("Имя", "Имя")),
        ("Имя Сезон 2", "", true, ("Имя", "Имя")),
        (
            "Карибский сезон 3 сезон, выпуск №10 [эфир от 06.12]",
            "",
            true,
            ("Карибский сезон", "Карибский сезон"),
        ),
        (
            "Женский стендап / Stand Up 8 сезон 5 выпуск [Эфир от 21.11]",
            "",
            true,
            ("Женский стендап", "Stand Up"),
        ),
        (
            "Охотничий сезон",
            "",
            true,
            ("Охотничий сезон", "Охотничий сезон"),
        ),
        (
            "Новый 2 сезон",
            "",
            false,
            ("Новый 2 сезон", "Новый 2 сезон"),
        ),
        ("", "Name", false, ("Name", "Name")),
        (" / ", "", true, ("", "")),
        ("", "", true, ("", "")),
    ] {
        let (n, o) = names(name, original, serial);
        assert_eq!((n.as_str(), o.as_str()), want, "{name} / {original}");
    }
}

#[test]
fn types_come_from_the_subsection() {
    for (category, subsection, want) in [
        ("movie", json!(["Драма"]), "movie"),
        ("serial", json!(null), "serial"),
        ("movie", json!(["Драма", "Мультфильм"]), "multfilm"),
        ("serial", json!(["Мультфильм"]), "multserial"),
        ("serial", json!(["Мультфильм", "Аниме"]), "anime"),
        ("movie", json!(["Аниме"]), "anime"),
        // У фильмов «Спорт» и «Исторический» — жанры.
        ("movie", json!(["Спорт", "Исторический"]), "movie"),
        (
            "video",
            json!(["Документальный", "Научный"]),
            "docuserial documovie",
        ),
        ("video", json!(["Исторический"]), "docuserial documovie"),
        ("video", json!(["Научный"]), "docuserial documovie"),
        ("video", json!(["Биография"]), "docuserial documovie"),
        (
            "video",
            json!(["Документальный", "Концерт"]),
            "docuserial documovie",
        ),
        (
            "video",
            json!(["Спорт", "Документальный"]),
            "docuserial documovie",
        ),
        ("video", json!(["Шоу"]), "tvshow"),
        ("video", json!(["Шоу", "Спорт"]), "tvshow"),
        (
            "video",
            json!(["Документальный", "Шоу"]),
            "docuserial tvshow",
        ),
        ("video", json!(["Спорт"]), "sport"),
        ("video", json!(["Концерт"]), "documovie tvshow"),
        ("video", json!(["Детское"]), "tvshow"),
        ("video", json!(["Клипы", "Шоу"]), ""),
        ("video", json!(["Документальный", "Трейлер"]), ""),
        ("video", json!(["Уроки"]), ""),
        ("video", json!(["Эротика"]), ""),
        ("video", json!(null), ""),
        ("music", json!(["Шоу"]), ""),
    ] {
        let types = record_types(category, &subsection).join(" ");
        assert_eq!(types, want, "{category} {subsection}");
    }
}

#[test]
fn sizes_like_the_site() {
    for (bytes, want) in [
        (0, "0.00 КБ"),
        (1_023_999, "1000.00 КБ"),
        (1_024_000, "0.98 МБ"),
        (1_048_575_999, "1000.00 МБ"),
        (1_048_576_000, "0.98 ГБ"),
        (57_940_000_000, "53.96 ГБ"),
        (1_073_741_824_000, "0.98 ТБ"),
    ] {
        assert_eq!(format_size(bytes), want, "{bytes}");
    }
}

#[test]
fn answers_of_the_api() {
    let parse = |body: &str| parse_page(HOST, body.as_bytes(), GoTime::now());
    let page = |before: Value| {
        let item = api_item(1, 5, "movie", "Имя", "");
        let foreign = api_item(2, 4, "game", "Игра", "");
        let body = json!({"result": {"items": [{"item": item}, {"item": foreign}, null], "before_date": before}});
        parse(&body.to_string()).unwrap()
    };
    for (before, want) in [
        (json!(4), Some(4)),
        (json!("4"), Some(4)),
        (json!(null), None),
        (json!(0), None),
    ] {
        let p = page(before.clone());
        assert_eq!((p.items.len(), p.before), (1, want), "{before}");
    }
    let empty = parse(r#"{"result":{"items":[]}}"#).unwrap();
    assert!(empty.items.is_empty() && empty.before.is_none());

    for (body, want) in [
        (
            r#"{"error":"bad &quot;json&quot;"}"#,
            "bitru: api.php: bad \"json\"",
        ),
        ("{}", "bitru: api.php answered without a list"),
        ("null", "bitru: api.php answered without a list"),
    ] {
        assert_eq!(parse(body).unwrap_err().message, want, "{body}");
    }
    let broken = parse("{\"result\":").unwrap_err().message;
    assert!(
        broken.starts_with("bitru: bad JSON from api.php: "),
        "{broken}"
    );
}

#[test]
fn dates_of_parsefromdate() {
    assert_eq!(parse_dd_mm_yyyy("29.02.2024"), Some((2024, 2, 29)));
    for bad in [
        "",
        "29.02.2026",
        "2026-02-01",
        "1.02.2026",
        "01.13.2026",
        "00.01.2026",
        "01.00.2026",
        "01.02.20266",
        "01.02.20х",
    ] {
        assert_eq!(parse_dd_mm_yyyy(bad), None, "{bad}");
    }
}

// -------------------------------------------------------------------- задачи

fn ts(s: &str) -> jiff::Timestamp {
    s.parse().unwrap()
}

fn secs(s: &str) -> i64 {
    ts(s).as_second()
}

#[test]
fn weeks_cover_every_second_once() {
    let mut tasks = Tasks::new();
    assert!(!add_weeks(
        &mut tasks,
        FIRST_YEAR,
        ts("2026-01-08T00:00:00Z")
    ));
    assert_eq!(tasks.len(), 14);
    let pages = |t: &Tasks, y: &str| t[y].iter().map(|t| t.page).collect::<Vec<_>>();
    assert_eq!(pages(&tasks, "2013"), (0..=52).collect::<Vec<_>>());
    // 8 января — первый день второй недели.
    assert_eq!(pages(&tasks, "2026"), [0, 1]);
    let mut earlier = Tasks::new();
    add_weeks(&mut earlier, 2026, ts("2026-01-07T23:59:59Z"));
    assert_eq!(pages(&earlier, "2026"), [0]);

    let mut next = secs("2013-01-01T00:00:00Z");
    for (year, list) in &tasks {
        for t in list {
            let (from, to) = week_bounds(year, t.page);
            assert_eq!(from, next, "{year} {}", t.page);
            assert!(to > from && to - from <= WEEK_SECONDS);
            next = to;
        }
    }
    assert_eq!(next, secs("2026-01-15T00:00:00Z"));

    // Новые недели добавляются, отметки прежних остаются; страницы сайта уходят.
    tasks.get_mut("2026").unwrap()[1].cycle_id = "c".into();
    tasks.get_mut("2026").unwrap().remove(0);
    tasks.insert("movie".into(), vec![Task::new(1)]);
    tasks.insert("2012".into(), vec![Task::new(1)]);
    assert!(add_weeks(
        &mut tasks,
        FIRST_YEAR,
        ts("2026-01-22T23:59:59Z")
    ));
    assert_eq!(pages(&tasks, "2026"), [0, 1, 2, 3]);
    assert_eq!(tasks["2026"][1].cycle_id, "c");
    assert_eq!(tasks.len(), 14);
    assert!(!add_weeks(
        &mut tasks,
        FIRST_YEAR,
        ts("2027-01-01T00:00:00Z")
    ));
    assert_eq!(pages(&tasks, "2026").len(), 53);
    assert_eq!(pages(&tasks, "2027"), [0]);
}

#[test]
fn the_next_pass_is_due_in_a_week() {
    let now = GoTime::from_unix(secs("2026-12-25T12:00:00Z"), 0);
    let due = |started_at: &str| {
        let c = cycle::Cycle {
            started_at: started_at.into(),
            ..cycle::Cycle::new("", 0)
        };
        pass_is_due(Some(&c), now)
    };
    assert!(pass_is_due(None, now));
    assert!(due("2026-12-18T12:00:00Z"));
    assert!(!due("2026-12-18T12:00:01Z"));
    assert!(due("мусор"));
}

// ------------------------------------------------------------ поддельный сайт

/// Браузер парсеру не нужен: обращение к нему видно среди запросов.
struct NoFlare(Arc<PauseLog>);

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        self.0.request("browser");
        Box::pin(async { V1Response::default() })
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Default)]
struct State {
    items: Vec<Value>,
    /// Ответы по порядку вместо обычных: (код, тело).
    answers: Vec<(u16, String)>,
    /// Раздачи, файл которых сайт не отдаёт.
    broken: Vec<i64>,
    /// Сайт режет частоту: каждый ответ — 429.
    limited: bool,
    /// Запрос, на который сайт не ответит (один раз).
    hang: Option<String>,
}

#[derive(Clone)]
struct Site {
    st: Arc<Mutex<State>>,
    log: Arc<PauseLog>,
}

impl Site {
    async fn start() -> (Site, String) {
        let site = Site {
            st: Arc::default(),
            log: Arc::default(),
        };
        let s = site.clone();
        let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let s = s.clone();
            async move {
                match s.answer(&uri, &headers) {
                    Some(answer) => answer,
                    None => std::future::pending().await,
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (site, url)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap()
    }

    fn put(&self, v: Value) {
        let id = v["torrent"]["id"].clone();
        let mut st = self.state();
        st.items.retain(|i| i["torrent"]["id"] != id);
        st.items.push(v);
    }

    fn answer(&self, uri: &Uri, headers: &HeaderMap) -> Option<Response> {
        assert_eq!(uri.path(), "/api.php", "только API");
        assert!(headers.get("cookie").is_none());
        let query = uri.query().unwrap_or("");
        let mut st = self.state();
        let id = query.strip_prefix("download=").map(|i| i.parse().unwrap());
        let list = query.strip_prefix("get=torrents&json=").map(|j| {
            let json: String = url_decode(j);
            serde_json::from_str::<Value>(&json).unwrap()
        });
        let what = match (&id, &list) {
            (Some(id), _) => format!("get {id}"),
            (_, Some(p)) => {
                assert_eq!(p["category"], json!(["movie", "serial", "video"]));
                assert_eq!(p["limit"], 100);
                let date = |k: &str| p[k].as_str().unwrap_or("").to_string();
                format!("list {}..{}", date("after_date"), date("before_date"))
            }
            _ => panic!("{query}"),
        };
        self.log.request(&what);
        if st.hang.as_ref() == Some(&what) {
            st.hang = None;
            return None;
        }
        Some(self.reply(&mut st, id, list))
    }

    fn reply(&self, st: &mut State, id: Option<i64>, list: Option<Value>) -> Response {
        if !st.answers.is_empty() {
            let (code, body) = st.answers.remove(0);
            return (StatusCode::from_u16(code).unwrap(), body).into_response();
        }
        if st.limited {
            return (StatusCode::TOO_MANY_REQUESTS, "").into_response();
        }
        if let Some(id) = id {
            if st.broken.contains(&id) {
                return (StatusCode::NOT_FOUND, "no file").into_response();
            }
            let added = st
                .items
                .iter()
                .find(|i| int(&i["torrent"]["id"]) == id)
                .map_or(0, |i| int(&i["torrent"]["added"]));
            return torrent(&format!("{id}-{added}")).into_response();
        }
        page(&st.items, &list.unwrap()).to_string().into_response()
    }

    /// Ответ на запрос самых новых раздач.
    fn first_page(&self) -> String {
        page(&self.state().items, &json!({"limit": 100})).to_string()
    }

    fn take(&self) -> Vec<String> {
        self.log.take()
    }

    /// Запросы без пауз.
    fn requests(&self) -> Vec<String> {
        let mut log = self.take();
        log.retain(|l| !l.starts_with("pause"));
        log
    }
}

/// Страница, как у живого API: новые первыми, границы не входят, на последней
/// странице `before_date` нет.
fn page(items: &[Value], params: &Value) -> Value {
    let bound = |k: &str, none: i64| params.get(k).map_or(none, int);
    let (after, before) = (bound("after_date", 0), bound("before_date", i64::MAX));
    let mut found: Vec<&Value> = items
        .iter()
        .filter(|i| (after + 1..before).contains(&int(&i["torrent"]["added"])))
        .collect();
    found.sort_by_key(|i| Reverse(int(&i["torrent"]["added"])));
    let limit = params["limit"].as_u64().unwrap() as usize;
    let more = found.len() > limit;
    found.truncate(limit);
    let mut result = json!({
        "items": found.iter().map(|i| json!({"item": i})).collect::<Vec<_>>()
    });
    if more {
        result["before_date"] = found.last().unwrap()["torrent"]["added"].clone();
    }
    json!({ "result": result })
}

fn url_decode(s: &str) -> String {
    let q = gourl::parse_query(&format!("x={s}"));
    q.get("x").to_string()
}

fn torrent(name: &str) -> Vec<u8> {
    let own = "http://tr.example/announce?passkey=0123456789abcdef0123";
    let public = "udp://tracker.example:80";
    format!(
        "d8:announce{}:{own}13:announce-listll{}:{own}el{}:{public}ee4:infod6:lengthi5e4:name{}:{name}ee",
        own.len(),
        own.len(),
        public.len(),
        name.len()
    )
    .into_bytes()
}

struct Env {
    parser: Parser,
    ctx: Arc<Ctx>,
    site: Site,
    host: String,
    dir: tempfile::TempDir,
}

impl Env {
    async fn new() -> Env {
        let (site, host) = Site::start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::defaults();
        cfg.trackers.bitru.host = format!(" {host}/ ");
        // Настройки с прода: браузер для сайта и пауза между страницами API не нужны.
        cfg.trackers.bitru.fetch_mode = "flaresolverr".into();
        cfg.trackers.bitru.parse_delay = 7000;
        cfg.log_parsers = true;
        cfg.trackers.bitru.log = true;
        let data = dir.path().join("Data");
        std::fs::create_dir_all(&data).unwrap();
        let db = Arc::new(Db::new(cfg.clone(), &data));
        let fetcher = Fetcher::new(cfg.clone(), &data, Arc::new(NoFlare(site.log.clone())));
        let ctx = Arc::new(Ctx::new(cfg, db, fetcher, data));
        ctx.record_pauses(site.log.clone());
        Env {
            parser: Env::parser(&ctx),
            ctx,
            site,
            host,
            dir,
        }
    }

    /// Каталог у подделки короче: с 2024 года.
    fn parser(ctx: &Arc<Ctx>) -> Parser {
        Parser {
            first_year: 2024,
            ..Parser::new(ctx.clone())
        }
    }

    /// Новый процесс на той же базе.
    fn restart(&mut self) {
        self.parser = Env::parser(&self.ctx);
    }

    fn config(&self, edit: impl FnOnce(&mut Config)) {
        let mut cfg = (*self.ctx.config()).clone();
        edit(&mut cfg);
        self.ctx.fetcher.update_config(cfg.clone());
        self.ctx.set_config(cfg);
    }

    fn url(&self, id: i64) -> String {
        format!("{}/details.php?id={id}", self.host)
    }

    fn bucket(&self, name: &str, original: &str) -> Bucket {
        let key = name_to_hash(name, original);
        self.ctx.db.open_read_or_empty(&key).unwrap()
    }

    fn record(&self, name: &str, id: i64) -> Torrent {
        self.bucket(name, name)
            .remove(&self.url(id))
            .flatten()
            .map(Arc::unwrap_or_clone)
            .unwrap_or_else(|| panic!("нет {id} в «{name}»"))
    }

    fn seed(&self, name: &str, original: &str, url: &str, t: &Value) {
        let mut b = self.bucket(name, original);
        b.insert(url.into(), t.as_object().cloned().map(Arc::new));
        let key = name_to_hash(name, original);
        self.ctx.db.save_bucket(&key, b, GoTime::now());
    }

    fn temp(&self, name: &str) -> Option<Value> {
        let path = self.dir.path().join("Data/temp").join(name);
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    fn plog(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("Data/log/bitru.log")).unwrap_or_default()
    }
}

type Outcome = Result<ParseResult, (ParseResult, CronError)>;

/// «статус fetched +added ~updated =skipped !failed ошибка».
fn sum(r: Outcome) -> String {
    let (r, e) = match r {
        Ok(r) => (r, String::new()),
        Err((r, e)) => (r, format!(" {}", e.message)),
    };
    format!(
        "{} {} +{} ~{} ={} !{}{e}",
        r.status, r.fetched, r.added, r.updated, r.skipped, r.failed
    )
}

fn field(t: &Torrent, k: &str) -> String {
    as_string(t.get(k)).into_owned()
}

/// Полдень 1 декабря 2026 года.
const T0: i64 = 1_796_126_400;

fn movie(id: i64, added: i64) -> Value {
    api_item(id, added, "movie", &format!("Фильм{id}"), "")
}

// -------------------------------------------------------------- новые раздачи

#[tokio::test(flavor = "multi_thread")]
async fn new_releases_and_the_repeat() {
    let e = Env::new().await;
    for i in 1..=3 {
        e.site.put(movie(i, T0 + i));
    }
    assert_eq!(sum(e.parser.parse().await), "ok 3 +3 ~0 =0 !0");
    // Новые первыми; между началами запросов — полсекунды.
    assert_eq!(
        e.site.take(),
        [
            "list ..",
            "pause 500",
            "get 3",
            "pause 500",
            "get 2",
            "pause 500",
            "get 1"
        ]
    );
    let t = e.record("Фильм3", 3);
    // Личный анонс в базу не попал, публичный остался.
    let magnet = field(&t, "magnet");
    assert!(magnet.starts_with("magnet:?xt=urn:btih:"), "{magnet}");
    assert!(
        magnet.ends_with("&tr=udp%3A%2F%2Ftracker.example%3A80") && !magnet.contains("passkey"),
        "{magnet}"
    );
    assert_eq!(t["quality"], 1080);
    assert_eq!(field(&t, "createTime"), "2026-12-01T12:00:03Z");
    // Время бакета — время записи, а не раздачи: иначе клиенты `/sync` её не увидят.
    let info = e.ctx.db.master_entries();
    let at = info[&name_to_hash("Фильм3", "Фильм3")].update_time;
    assert!(unix(GoTime::now()) - unix(at) < 60);
    assert!(e.temp("bitru_gaps.json").is_none());
    assert_eq!(e.plog().lines().count(), 3);

    // Повтор: один запрос, записи не трогаются.
    e.site.log.advance(Duration::from_secs(60));
    assert_eq!(sum(e.parser.parse().await), "ok 3 +0 ~0 =3 !0");
    assert_eq!(e.site.take(), ["list .."]);
    assert_eq!(e.record("Фильм3", 3), t);

    // Сиды меняются, время записи — нет.
    let mut v = movie(3, T0 + 3);
    v["torrent"]["seeders"] = "50".into();
    e.site.put(v);
    assert_eq!(sum(e.parser.parse().await), "ok 3 +0 ~1 =2 !0");
    let now = e.record("Фильм3", 3);
    assert_eq!(now["sid"], 50);
    assert_eq!(now["updateTime"], t["updateTime"]);
    let info = e.ctx.db.master_entries();
    assert_eq!(info[&name_to_hash("Фильм3", "Фильм3")].update_time, at);
    assert_eq!(e.site.requests(), ["list .."]);

    // Имя из одних знаков: бакета у такой раздачи нет.
    e.site.put(api_item(4, T0 + 4, "movie", "!!!", ""));
    assert_eq!(sum(e.parser.parse().await), "ok 4 +0 ~0 =4 !0");
    assert_eq!(e.site.requests(), ["list .."]);
}

/// Вышла серия: сайт ставит раздаче новое время, и `.torrent` нужен снова. Бакет
/// прежний. Правка названия без нового времени файла не меняет.
#[tokio::test(flavor = "multi_thread")]
async fn an_updated_release() {
    let e = Env::new().await;
    let serial = |added: i64, name: &str, size: &str| {
        let mut v = api_item(7, added, "serial", name, "Fire Country");
        v["torrent"]["size"] = size.into();
        v
    };
    let record = || {
        let b = e.bucket("Страна пожаров", "Fire Country");
        assert_eq!(b.len(), 1);
        b.into_values().next().flatten().unwrap()
    };
    e.site
        .put(serial(T0, "Страна пожаров 4 сезон (1-14 из 20)", "1000000"));
    e.parser.parse().await.unwrap();
    let old = record();
    e.site.requests();

    e.site
        .put(serial(T0, "Страна пожаров 4 сезон (1-14 из 22)", "1000000"));
    assert_eq!(sum(e.parser.parse().await), "ok 1 +0 ~1 =0 !0");
    assert_eq!(e.site.requests(), ["list .."]);
    let renamed = record();
    assert_eq!(renamed["magnet"], old["magnet"]);
    assert!(field(&renamed, "title").contains("из 22"));

    e.site.put(serial(
        T0 + 60,
        "Страна пожаров 4 сезон (1-15 из 22)",
        "1100000",
    ));
    assert_eq!(sum(e.parser.parse().await), "ok 1 +0 ~1 =0 !0");
    assert_eq!(e.site.requests(), ["list ..", "get 7"]);
    let new = record();
    assert_ne!(new["magnet"], old["magnet"]);
    assert_eq!(field(&new, "createTime"), "2026-12-01T12:01:00Z");

    // Файл обновления не отдаётся: запись остаётся прежней, и её просят снова.
    e.site.put(serial(
        T0 + 120,
        "Страна пожаров 4 сезон (1-16 из 22)",
        "1200000",
    ));
    e.site.state().broken = vec![7];
    assert_eq!(sum(e.parser.parse().await), "ok 1 +0 ~0 =0 !1");
    assert_eq!(record(), new);
    e.site.state().broken.clear();
    assert_eq!(sum(e.parser.parse().await), "ok 1 +0 ~1 =0 !0");
}

/// Записи прежних парсеров: со страниц сайта (время прогона с долями секунды или
/// без секунд) и из API.
#[tokio::test(flavor = "multi_thread")]
async fn records_of_the_old_parsers() {
    let e = Env::new().await;
    let size = "4.61 ГБ";
    let magnet = "magnet:?xt=urn:btih:0123456789012345678901234567890123456789";
    let personal = format!("{magnet}&tr=http%3A%2F%2Ftr.example%2Fa%3Fpasskey%3D0123456789abcdef");
    for (id, created, size, magnet) in [
        (1, "2026-12-01T20:14:58.594386521Z", size, &*personal),
        (2, "2026-12-01T20:14:58.594386521Z", "3.00 ГБ", magnet),
        (3, "2026-12-01T15:00:00Z", size, magnet),
        (4, "2026-12-01T12:00:59Z", size, magnet),
        (5, "2026-12-01T12:00:05Z", "3.00 ГБ", magnet),
        (6, "2026-12-01T12:00:06Z", size, " "),
    ] {
        let name = format!("Фильм{id}");
        let old = json!({
            "trackerName": "bitru", "types": ["movie"], "url": e.url(id), "title": "Прежнее",
            "name": name, "originalname": name, "sid": 1, "sizeName": size, "magnet": magnet,
            "createTime": created, "updateTime": "2026-12-01T20:14:58Z"
        });
        e.seed(&name, &name, &e.url(id), &old);
        e.site.put(movie(id, T0 + id));
    }
    assert_eq!(sum(e.parser.parse().await), "ok 6 +0 ~6 =0 !0");
    assert_eq!(
        e.site.requests(),
        ["list ..", "get 6", "get 4", "get 2"],
        "файл нужен без magnet, при новом времени и при другом размере"
    );
    for id in 1..=6 {
        let t = e.record(&format!("Фильм{id}"), id);
        assert_eq!(field(&t, "createTime"), format!("2026-12-01T12:00:0{id}Z"));
        assert!(field(&t, "title").ends_with("WEB-DL 1080p | AVC"));
        assert_eq!(t["quality"], 1080);
    }
    assert_eq!(field(&e.record("Фильм1", 1), "magnet"), magnet);

    // Неверно только время.
    let mut t = e.record("Фильм3", 3);
    t.insert("createTime".into(), "2026-12-01T15:00:00Z".into());
    e.seed("Фильм3", "Фильм3", &e.url(3), &t.into());
    assert_eq!(sum(e.parser.parse().await), "ok 6 +0 ~1 =5 !0");
    assert_eq!(e.site.requests(), ["list .."]);
    assert_eq!(
        field(&e.record("Фильм3", 3), "createTime"),
        "2026-12-01T12:00:03Z"
    );
}

/// Обход идёт вглубь до записанной раздачи; раздачи с одним временем на границе
/// страниц не теряются.
#[tokio::test(flavor = "multi_thread")]
async fn pages_until_a_known_release() {
    let e = Env::new().await;
    // 250 раздач, у сотой и сто первой время одно.
    for i in 0..250 {
        let shift = if i >= 100 { i - 1 } else { i };
        e.site.put(movie(1000 + i, T0 - shift));
    }
    assert_eq!(sum(e.parser.parse().await), "ok 250 +250 ~0 =0 !0");
    let lists = |log: Vec<String>| -> Vec<String> {
        log.into_iter().filter(|l| l.starts_with("list")).collect()
    };
    assert_eq!(
        lists(e.site.requests()),
        [
            "list ..".to_string(),
            format!("list ..{}", T0 - 98),
            format!("list ..{}", T0 - 196)
        ]
    );
    for i in 0..150 {
        e.site.put(movie(2000 + i, T0 + 1 + i));
    }
    assert_eq!(sum(e.parser.parse().await), "ok 199 +150 ~0 =49 !0");
    assert_eq!(lists(e.site.requests()).len(), 2);
    // `parselatest` на записанном не останавливается.
    assert_eq!(sum(e.parser.parse_latest(3).await), "ok 298 +0 ~0 =298 !0");
    assert_eq!(lists(e.site.requests()).len(), 3);
    assert_eq!(sum(e.parser.parse_latest(0).await), "ok 400 +0 ~0 =400 !0");
    assert_eq!(lists(e.site.requests()).len(), 5);

    // Последняя раздача страницы есть в базе, но без magnet, и обход идёт дальше.
    let last = T0 + 1 + 50;
    let name = "Фильм2050";
    let mut t = e.record(name, 2050);
    let magnet = t.insert("magnet".into(), "".into()).unwrap();
    e.seed(name, name, &e.url(2050), &t.clone().into());
    assert_eq!(sum(e.parser.parse().await), "ok 199 +0 ~1 =198 !0");
    assert_eq!(lists(e.site.requests()).len(), 2);
    // Или с прежним временем: её обновили.
    t.insert("magnet".into(), magnet);
    let earlier = gotime::format_rfc3339_nano(GoTime::from_unix(last - 60, 0));
    t.insert("createTime".into(), earlier.into());
    e.seed(name, name, &e.url(2050), &t.into());
    assert_eq!(sum(e.parser.parse().await), "ok 199 +0 ~1 =198 !0");
    assert_eq!(lists(e.site.requests()).len(), 2);
    // Обход с даты на записанном не останавливается.
    let r = e.parser.parse_from_date("01.12.2026").await;
    assert_eq!(sum(r), "ok 400 +0 ~0 =400 !0");
}

/// Больше сотни раздач с одним временем: граница всё равно сдвигается.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_of_one_second_does_not_loop() {
    let e = Env::new().await;
    for i in 0..150 {
        e.site.put(movie(1000 + i, T0));
    }
    e.site.put(movie(1, T0 - 5));
    assert_eq!(sum(e.parser.parse_latest(9).await), "ok 101 +101 ~0 =0 !0");
    let mut log = e.site.requests();
    log.retain(|l| l.starts_with("list"));
    assert_eq!(
        log,
        [
            "list ..".to_string(),
            format!("list ..{}", T0 + 1),
            format!("list ..{T0}")
        ]
    );
}

/// 429 пережидается, а не прошёл — час тишины. Обход продолжается с той раздачи, на
/// которой встал, и после перезапуска.
#[tokio::test(flavor = "multi_thread")]
async fn the_rate_limit() {
    let mut e = Env::new().await;
    for i in 0..130 {
        e.site.put(movie(1000 + i, T0 - i));
    }
    // Один отказ — пауза 5 секунд, и тот же запрос снова.
    e.site.state().answers = vec![(429, String::new())];
    e.site.state().broken = vec![1003];
    let parser = &e.parser;
    let site = e.site.clone();
    let watch = async {
        // Дошли до пятой раздачи — сайт начинает отказывать.
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            if e.plog().contains("1003") {
                site.state().limited = true;
                break;
            }
        }
    };
    let (r, ()) = tokio::join!(parser.parse(), watch);
    let r = r.unwrap();
    assert_eq!(r.status, "rate_limited");
    assert!((3..100).contains(&r.added) && r.failed == 1, "{r:?}");
    let log = e.site.take();
    assert_eq!(log[..3], ["list ..", "pause 5000", "list .."]);
    let stopped = format!("get {}", 1000 + r.added + 1);
    assert_eq!(
        log[log.len() - 9..],
        [
            &*stopped,
            "pause 5000",
            &*stopped,
            "pause 15000",
            &*stopped,
            "pause 30000",
            &*stopped,
            "pause 60000",
            &*stopped
        ]
    );
    let next = T0 - r.added as i64;
    assert_eq!(
        e.temp("bitru_gaps.json").unwrap(),
        json!([{"before": next - 1 + 1, "after": null, "pages": 19}])
    );

    // Час — ни одного запроса, чем ни зови.
    e.site.log.advance(Duration::from_secs(3599));
    assert_eq!(e.parser.parse().await.unwrap().status, "rate_limited");
    assert_eq!(
        e.parser.parse_latest(1).await.unwrap().status,
        "rate_limited"
    );
    assert_eq!(
        e.parser.parse_all_task(false).await.unwrap().status,
        "rate_limited"
    );
    assert_eq!(e.site.take(), [""; 0]);

    // Дальше — сначала новое, затем недочитанное.
    e.site.log.advance(Duration::from_secs(1));
    e.site.state().limited = false;
    e.site.put(movie(5000, T0 + 9));
    e.restart();
    assert_eq!(e.parser.parse().await.unwrap().status, "ok");
    assert!(e.temp("bitru_gaps.json").is_none());
    let log = e.site.requests();
    assert_eq!(log[0], "list ..");
    assert!(log.contains(&"get 5000".into()));
    assert_eq!(e.ctx.db.sorted_master_keys().len(), 130);
}

/// Недочитанный кусок читается после новых раздач и отдельно от них.
#[tokio::test(flavor = "multi_thread")]
async fn gaps_are_finished_later() {
    let e = Env::new().await;
    for i in 0..260 {
        e.site.put(movie(1000 + i, T0 - i));
    }
    let first = e.parser.parse_latest(1).await;
    assert_eq!(sum(first), "ok 100 +100 ~0 =0 !0");
    e.site.requests();
    std::fs::write(
        e.dir.path().join("Data/temp/bitru_gaps.json"),
        json!([{"before": T0 - 99, "after": null, "pages": 5}]).to_string(),
    )
    .unwrap();
    let first_page = e.site.first_page();
    e.site.state().answers = vec![(200, first_page), (500, String::new())];
    assert_eq!(
        sum(e.parser.parse().await),
        "ok 100 +0 ~0 =100 !0 bitru: api.php answered status 500"
    );
    assert_eq!(
        e.temp("bitru_gaps.json").unwrap(),
        json!([{"before": T0 - 99, "after": null, "pages": 4}])
    );
    e.site.requests();
    assert_eq!(sum(e.parser.parse().await), "ok 260 +160 ~0 =100 !0");
    let mut log = e.site.requests();
    log.retain(|l| l.starts_with("list"));
    assert_eq!(
        log,
        [
            "list ..".to_string(),
            format!("list ..{}", T0 - 99),
            format!("list ..{}", T0 - 198)
        ]
    );
    assert!(e.temp("bitru_gaps.json").is_none());

    // У куска осталась одна страница — больше одной и не читается, даже если дальше
    // раздачи есть и даже если она не прочиталась.
    let gaps = e.dir.path().join("Data/temp/bitru_gaps.json");
    let last_page = json!([{"before": T0 + 1, "after": 0, "pages": 1}]).to_string();
    for answer in [None, Some((500, String::new()))] {
        std::fs::write(&gaps, &last_page).unwrap();
        e.site.state().answers = answer
            .map(|a| vec![(200, e.site.first_page()), a])
            .unwrap_or_default();
        let _ = e.parser.parse().await;
        assert_eq!(e.site.requests().len(), 2);
        assert!(!gaps.exists());
    }

    // Помнятся последние двадцать.
    let many: Vec<Gap> = (1..=25)
        .map(|before| Gap {
            before,
            after: None,
            pages: 1,
        })
        .collect();
    e.parser.save_gaps(&many);
    let kept: Vec<i64> = e.parser.load_gaps().iter().map(|g| g.before).collect();
    assert_eq!(kept, (6..=25).collect::<Vec<_>>());
}

/// Процесс убили посреди страницы: место, с которого продолжать, уже в файле.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_crawl_is_continued() {
    let mut e = Env::new().await;
    for i in 0..150 {
        e.site.put(movie(1000 + i, T0 - i));
    }
    let page = format!("list ..{}", T0 - 98);
    e.site.state().hang = Some(page.clone());
    let asked = async {
        while e.site.state().hang.is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = e.parser.parse() => panic!("сайт не ответил, а обход кончился"),
        () = asked => {}
    }
    assert_eq!(e.site.requests().last(), Some(&page));
    e.restart();
    assert_eq!(sum(e.parser.parse().await), "ok 150 +50 ~0 =100 !0");
}

/// Один запуск читает не больше 20 страниц: пустая база не тянет весь каталог.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_is_limited_to_twenty_pages() {
    let e = Env::new().await;
    {
        let mut st = e.site.state();
        // Без имён: проверяются только страницы.
        st.items = (0..2500)
            .map(|i| json!({"torrent": {"id": i + 1, "added": T0 - i}}))
            .collect();
    }
    assert_eq!(sum(e.parser.parse().await), "ok 0 +0 ~0 =0 !0");
    assert_eq!(e.site.requests().len(), 20);
    assert!(e.temp("bitru_gaps.json").is_none(), "глубже — parsealltask");

    // С датой обход идёт до неё, сколько бы запусков это ни заняло.
    let from = |s: &str| s.to_string();
    let r = e.parser.parse_from_date(&from(" 01.12.2026 ")).await;
    assert_eq!(sum(r), "ok 0 +0 ~0 =0 !0");
    let log = e.site.requests();
    let after = secs("2026-12-01T00:00:00Z") - 1;
    assert_eq!(log.len(), 20);
    assert_eq!(log[0], format!("list {after}.."));
    assert_eq!(log[1], format!("list {after}..{}", T0 - 98));
    assert_eq!(e.temp("bitru_gaps.json").unwrap()[0]["after"], after);
    e.parser.parse().await.unwrap();
    assert!(
        e.site.requests().len() == 20 && e.temp("bitru_gaps.json").is_some(),
        "новые раздачи съели весь запуск"
    );
    assert_eq!(
        sum(e.parser.parse_from_date("2026-12-01").await),
        "bad lastnewtor (use dd.MM.yyyy) 0 +0 ~0 =0 !0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_of_the_api() {
    let e = Env::new().await;
    e.site.put(movie(1, T0));
    for (answers, want, requests) in [
        // 403 без челленджа: браузер тут не поможет.
        (
            vec![(403, "")],
            "ok 0 +0 ~0 =0 !0 bitru: api.php answered status 403",
            1,
        ),
        (
            vec![(200, r#"{"error":"wrong date"}"#)],
            "ok 0 +0 ~0 =0 !0 bitru: api.php: wrong date",
            1,
        ),
        (
            vec![(503, "")],
            "ok 0 +0 ~0 =0 !0 bitru: api.php answered status 503",
            1,
        ),
        // Страница вместо JSON — запрос повторяется один раз.
        (
            vec![(200, " <html>"), (200, "<html>")],
            "ok 0 +0 ~0 =0 !0 bitru: api.php answered an HTML page",
            2,
        ),
        (
            vec![(200, "<html>"), (200, r#"{"result":{"items":[]}}"#)],
            "ok 0 +0 ~0 =0 !0",
            2,
        ),
    ] {
        e.site.state().answers = answers.iter().map(|(c, b)| (*c, b.to_string())).collect();
        assert_eq!(sum(e.parser.parse().await), want);
        assert_eq!(e.site.requests().len(), requests, "{want}");
        assert!(e.temp("bitru_gaps.json").is_none());
    }
    // Не `.torrent` — раздача пропускается.
    let list = e.site.first_page();
    e.site.state().answers = vec![(200, list), (200, "мусор".into())];
    assert_eq!(sum(e.parser.parse().await), "ok 1 +0 ~0 =0 !1");
    assert!(e.plog().contains("details.php?id=1"));
    assert_eq!(e.ctx.db.sorted_master_keys().len(), 0);
}

/// Двадцать отказов подряд — сайт не отдаёт файлы вообще; удача посреди начинает счёт
/// заново. Непринятые раздачи обход попросит снова.
#[tokio::test(flavor = "multi_thread")]
async fn refused_downloads_stop_the_crawl() {
    let e = Env::new().await;
    for i in 0..60 {
        e.site.put(movie(1000 + i, T0 - i));
    }
    e.site.state().broken = (1000..1019).chain(1020..1060).collect();
    let r = sum(e.parser.parse().await);
    assert_eq!(
        r,
        "ok 60 +1 ~0 =0 !39 bitru: 20 .torrent downloads in a row were refused"
    );
    assert_eq!(e.site.requests().len(), 41);
    assert_eq!(
        e.temp("bitru_gaps.json").unwrap(),
        json!([{"before": T0 - 19, "after": null, "pages": 19}])
    );
}

/// Бакет, который не читается, не мешает остальным раздачам страницы.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_bucket() {
    let e = Env::new().await;
    for i in 1..=3 {
        e.site.put(movie(i, T0 + i));
    }
    let path = e.ctx.db.path_db(&name_to_hash("Фильм2", "Фильм2"));
    std::fs::create_dir_all(&path).unwrap();
    assert_eq!(sum(e.parser.parse().await), "ok 3 +2 ~0 =0 !1");
    assert_eq!(e.site.requests(), ["list ..", "get 3", "get 1"]);
    let log = e.plog();
    assert!(log.contains(&e.url(2)), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn refusals_before_any_request() {
    let e = Env::new().await;
    e.config(|c| c.disable_trackers = vec![" Bitru ".into()]);
    let statuses = async || {
        [
            e.parser.parse().await.unwrap().status,
            e.parser.parse_latest(1).await.unwrap().status,
            e.parser.parse_from_date("01.01.2026").await.unwrap().status,
            e.parser.parse_all_task(true).await.unwrap().status,
        ]
    };
    assert_eq!(statuses().await, ["disabled"; 4]);
    e.config(|c| {
        c.disable_trackers = vec![];
        c.trackers.bitru.host = " / ".into();
    });
    assert_eq!(statuses().await, ["config missing"; 4]);
    {
        let _fresh = RunFlag::try_take(&e.parser.fresh).unwrap();
        assert_eq!(
            statuses().await,
            ["work", "work", "work", "config missing"],
            "полный обход идёт рядом с обходом новых"
        );
    }
    let _full = RunFlag::try_take(&e.parser.full).unwrap();
    assert_eq!(statuses().await[3], "work");
    assert_eq!(e.site.take(), [""; 0]);
}

// -------------------------------------------------------------- весь каталог

fn week_count(tasks: &Tasks) -> usize {
    tasks.values().map(Vec::len).sum()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_whole_catalogue() {
    let mut e = Env::new().await;
    // Прежние задачи — страницы сайта — и их цикл.
    let temp = e.dir.path().join("Data/temp");
    std::fs::create_dir_all(&temp).unwrap();
    std::fs::write(
        temp.join("bitru_taskParse.json"),
        r#"{"movie":[{"updateTime":"0001-01-01T00:00:00","page":1}]}"#,
    )
    .unwrap();
    std::fs::write(
        temp.join("bitru_parseAllCycle.json"),
        r#"{"cycleId":"old","startedAt":"2099-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    e.restart();

    // Самая старая раздача, границы недель и лет, неделя в две с лишним страницы.
    let year = secs("2025-01-01T00:00:00Z");
    let mut ids = vec![
        (1, secs("2024-01-01T00:00:00Z")),
        (2, year - 1),
        (3, year),
        (4, year + WEEK_SECONDS - 1),
        (5, year + WEEK_SECONDS),
    ];
    ids.extend((0..250).map(|i| (1000 + i, secs("2025-06-10T00:00:00Z") - i * 60)));
    for (id, added) in &ids {
        e.site.put(movie(*id, *added));
    }
    assert_eq!(
        sum(e.parser.parse_all_task(false).await),
        "ok 255 +255 ~0 =0 !0"
    );
    assert_eq!(e.ctx.db.sorted_master_keys().len(), 255);
    let tasks = e.parser.lock_tasks().clone();
    assert!(!tasks.contains_key("movie"));
    let log = e.site.requests();
    let lists: Vec<&String> = log.iter().filter(|l| l.starts_with("list")).collect();
    assert_eq!(lists.len(), week_count(&tasks) + 2);
    // Новые недели первыми.
    let (year_now, last) = tasks.last_key_value().unwrap();
    let (from, to) = week_bounds(year_now, last.last().unwrap().page);
    assert_eq!(*lists[0], format!("list {}..{to}", from - 1));
    let first = secs("2024-01-01T00:00:00Z");
    assert_eq!(
        **lists.last().unwrap(),
        format!("list {}..{}", first - 1, first + WEEK_SECONDS)
    );

    // Карта старых записей больше не нужна, а у недель есть время обхода.
    assert!(e.parser.known.lock().await.is_none());
    let now = unix(GoTime::now());
    for t in tasks.values().flatten() {
        let at = gotime::parse_rfc3339_strict(&t.update_time).unwrap();
        assert!(now - unix(at) < 60, "{}", t.update_time);
    }

    // Пройденный каталог неделю не трогается — и после перезапуска.
    assert_eq!(
        sum(e.parser.parse_all_task(false).await),
        "ok 0 +0 ~0 =0 !0"
    );
    e.restart();
    assert_eq!(
        sum(e.parser.parse_all_task(false).await),
        "ok 0 +0 ~0 =0 !0"
    );
    assert_eq!(e.site.requests().len(), 0);

    // Через неделю — новый обход: файлы не качаются.
    let mut c = e.temp("bitru_parseAllCycle.json").unwrap();
    assert_ne!(c["cycleId"], "old");
    c["startedAt"] = "2026-01-01T00:00:00Z".into();
    std::fs::write(temp.join("bitru_parseAllCycle.json"), c.to_string()).unwrap();
    assert_eq!(
        sum(e.parser.parse_all_task(false).await),
        "ok 255 +0 ~0 =255 !0"
    );
    assert!(e.site.requests().iter().all(|l| l.starts_with("list")));
    // `force` не ждёт и недели: это новый обход.
    let cycle = || e.temp("bitru_parseAllCycle.json").unwrap()["cycleId"].clone();
    let before = cycle();
    assert_eq!(
        sum(e.parser.parse_all_task(true).await),
        "ok 255 +0 ~0 =255 !0"
    );
    assert_ne!(cycle(), before);
    // А посреди обхода — все недели, и пройденные тоже.
    e.site.requests();
    e.parser.lock_tasks().get_mut("2024").unwrap()[0].cycle_id = String::new();
    assert_eq!(
        sum(e.parser.parse_all_task(true).await),
        "ok 255 +0 ~0 =255 !0"
    );
    assert_eq!(e.site.requests().len(), week_count(&tasks) + 2);
}

/// Обход оборвался — следующий запуск продолжает с той же недели.
#[tokio::test(flavor = "multi_thread")]
async fn the_catalogue_resumes() {
    let mut e = Env::new().await;
    let total = week_count(&e.parser.update_tasks_parse().unwrap());
    let empty = r#"{"result":{"items":[]}}"#.to_string();
    // Две недели прочитаны, третья — нет, четвёртая прочитана; затем три отказа подряд.
    let ok = || (200, empty.clone());
    let bad = || (500, String::new());
    e.site.state().answers = vec![ok(), ok(), bad(), ok(), bad(), bad(), bad()];
    assert_eq!(
        sum(e.parser.parse_all_task(false).await),
        "ok 0 +0 ~0 =0 !0 bitru: api.php answered status 500"
    );
    let failed = e.site.requests()[2].clone();
    let fails = |e: &Env| -> Vec<u32> {
        let tasks = e.parser.lock_tasks();
        let mut all: Vec<_> = tasks
            .values()
            .flatten()
            .map(|t| t.fail_count as u32)
            .collect();
        all.retain(|n| *n > 0);
        all
    };
    assert_eq!(fails(&e), [1; 4]);

    e.restart();
    e.site.state().answers = vec![bad(), ok(), bad(), ok()];
    e.parser.parse_all_task(false).await.unwrap();
    let log = e.site.requests();
    assert_eq!(log[0], failed);
    assert_eq!(log.len(), total - 3, "три недели уже прочитаны");
    assert_eq!(fails(&e), [2, 2]);

    // Третья неудача закрывает неделю до следующего обхода.
    e.site.state().answers = vec![bad(), ok()];
    e.parser.parse_all_task(false).await.unwrap();
    assert_eq!(e.site.requests().len(), 2);
    e.parser.parse_all_task(false).await.unwrap();
    assert_eq!(e.site.requests().len(), 0);
}

/// Старые записи одной раздачи: имя вместе с сезоном (каждая серия — в новом бакете)
/// и другой адрес сайта. Остаётся одна, magnet берётся у самой новой.
#[tokio::test(flavor = "multi_thread")]
async fn old_copies_are_merged() {
    let e = Env::new().await;
    let magnet = |c: char| format!("magnet:?xt=urn:btih:{}", c.to_string().repeat(40));
    let old = |url: &str, name: &str, created: &str, magnet: &str| {
        json!({
            "trackerName": "bitru", "types": ["serial"], "url": url, "title": name,
            "name": name, "originalname": "Fire Country", "sid": 1, "sizeName": "4.61 ГБ",
            "magnet": magnet, "createTime": created, "updateTime": created,
            "ffprobe_tryingdata": 2
        })
    };
    let (n13, n14, n15) = (
        "Страна пожаров 4 сезон (1-13 из 20)",
        "Страна пожаров 4 сезон (1-14 из 20)",
        "Страна пожаров 4 сезон (1-15 из 20)",
    );
    let other = "https://bitru.example/details.php?id=7";
    let en = "Fire Country";
    let at = |s: i64| gotime::format_rfc3339_nano(GoTime::from_unix(T0 + s, 0));
    e.seed(
        n13,
        en,
        &e.url(7),
        &old(&e.url(7), n13, &at(-200), &magnet('a')),
    );
    e.seed(
        n14,
        en,
        &e.url(7),
        &old(&e.url(7), n14, &at(0), &magnet('b')),
    );
    e.seed(n15, en, &e.url(7), &old(&e.url(7), n15, &at(50), ""));
    e.seed(n13, en, other, &old(other, n13, &at(-300), &magnet('c')));
    // Соседи: другой трекер с тем же номером и раздача, которой в API нет.
    let mut foreign = old("https://x/details.php?id=7", n13, &at(0), &magnet('d'));
    foreign["trackerName"] = "kinozal".into();
    e.seed(n13, en, "https://x/details.php?id=7", &foreign);
    e.seed(
        n14,
        en,
        &e.url(8),
        &old(&e.url(8), n14, &at(0), &magnet('e')),
    );

    e.site.put(api_item(7, T0, "serial", n14, en));
    assert_eq!(
        sum(e.parser.parse_all_task(false).await),
        "ok 1 +0 ~1 =0 !0"
    );
    assert!(e.site.requests().iter().all(|l| l.starts_with("list")));
    let b = e.bucket("Страна пожаров", en);
    let t = b[&e.url(7)].clone().unwrap();
    assert_eq!(b.len(), 1);
    assert_eq!(field(&t, "magnet"), magnet('b'));
    assert_eq!(field(&t, "name"), "Страна пожаров");
    assert_eq!(field(&t, "url"), e.url(7));
    let urls = |name: &str| e.bucket(name, en).into_keys().collect::<Vec<_>>();
    assert_eq!(urls(n13), ["https://x/details.php?id=7"]);
    assert_eq!(urls(n14), [e.url(8)]);
    assert!(urls(n15).is_empty());
    let keys = e.ctx.db.sorted_master_keys();
    assert!(!keys.contains(&name_to_hash(n15, en).into()), "{keys:?}");

    // Запись уже верная, осталась только лишняя копия.
    let name = "Страна пожаров";
    e.seed(name, en, other, &old(other, name, &at(-300), &magnet('c')));
    assert_eq!(sum(e.parser.parse_all_task(true).await), "ok 1 +0 ~1 =0 !0");
    let b = e.bucket(name, en);
    assert_eq!(b.keys().collect::<Vec<_>>(), [&e.url(7)]);
    assert_eq!(b[&e.url(7)].clone().unwrap(), t);

    // Копия новее записи: magnet — её.
    e.seed(n13, en, other, &old(other, n13, &at(60), &magnet('c')));
    assert_eq!(sum(e.parser.parse_all_task(true).await), "ok 1 +0 ~1 =0 !0");
    let t = e.bucket(name, en)[&e.url(7)].clone().unwrap();
    assert_eq!(field(&t, "magnet"), magnet('c'));
    assert_eq!(field(&t, "createTime"), at(0));
}

/// Обход новых раздач и полный идут рядом, но запросы — через одну очередь.
#[tokio::test(flavor = "multi_thread")]
async fn one_queue_for_everything() {
    let e = Env::new().await;
    for i in 1..=5 {
        e.site.put(movie(i, T0 + i));
    }
    let (a, b) = tokio::join!(e.parser.parse(), e.parser.parse_all_task(false));
    assert_eq!(
        (a.unwrap().status, b.unwrap().status),
        ("ok".into(), "ok".into())
    );
    let log = e.site.take();
    for pair in log.windows(2) {
        assert!(
            pair.iter().any(|l| l == "pause 500"),
            "два запроса подряд: {pair:?}"
        );
    }
    assert_eq!(e.ctx.db.sorted_master_keys().len(), 5);
}

/// Имена бакетов не зависят от порядка раздач: пустых записей не остаётся.
#[test]
fn record_ids() {
    let ids: BTreeMap<&str, Option<i64>> = [
        ("https://bitru.org/details.php?id=15", Some(15)),
        ("http://x/details.php?id=", None),
        ("http://x/details.php?id=1#a", None),
        ("http://x/viewtopic.php?t=1", None),
    ]
    .into();
    for (url, want) in ids {
        assert_eq!(record_id(url), want, "{url}");
    }
}
