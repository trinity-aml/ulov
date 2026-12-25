//! anibelka: разбор на тех же снимках страниц, что и в jacred-go
//! (`cron/anibelka/testdata`, сняты без входа 2026-07-25), и все четыре
//! операции `/cron/anibelka/*` против локального сервера с этими снимками.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use jiff::tz::TimeZone;
use serde_json::json;
use ulov_cron::anibelka::{self, ListingItem, SECTIONS, TopicInfo};
use ulov_cron::{Cron, cycle};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, GoTime, gotime};

#[path = "support/voices.rs"]
mod voices;

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/anibelka")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

fn moscow() -> TimeZone {
    TimeZone::get("Europe/Moscow").unwrap()
}

#[test]
fn parse_listing_html() {
    let items = anibelka::parse_listing_html(&fixture("forum_f33.html"));
    assert!(!items.is_empty());
    for (i, it) in items.iter().enumerate() {
        assert!(!it.topic_id.is_empty(), "row {i}: empty topic id");
        // Закреплённые служебные темы без торрента не должны дойти до запроса темы.
        assert!(
            it.title.starts_with('['),
            "row {i}: service topic leaked: {:?}",
            it.title
        );
    }
    assert_eq!(
        items[0].title,
        "[rus] Фермерская жизнь в ином мире / Isekai Nonbiri Nouka [2TV][2023-2026, повседневность, фэнтези]"
    );
    assert_eq!(items[0].topic_id, "1849");
}

#[test]
fn parse_topic_html() {
    let info = anibelka::parse_topic_html(&fixture("topic_rus.html"), &moscow()).unwrap();
    // В теме ещё постер с тем же адресом; не тот id — JPEG вместо торрента.
    assert_eq!(info.torrent_id, "7316");
    assert_eq!(info.size_name, "4.75 ГБ");
    assert_eq!((info.sid, info.pir), (5, 0));
    assert!(gotime::format_rfc3339_nano(info.create_time).starts_with("2026-07-23T"));

    let film = anibelka::parse_topic_html(&fixture("topic_mv.html"), &moscow()).unwrap();
    assert!(
        !film.torrent_id.is_empty() && !film.size_name.is_empty(),
        "{film:?}"
    );
}

#[test]
fn parse_title() {
    let cases = [
        // Одна косая черта: русское / ромадзи.
        (
            "[rus] Фермерская жизнь в ином мире / Isekai Nonbiri Nouka [2TV][2023-2026, повседневность]",
            "Фермерская жизнь в ином мире",
            "Isekai Nonbiri Nouka",
            2023,
        ),
        (
            "[mv] Вторая страна / Ni no Kuni [R,S][2019, приключения, фэнтези]",
            "Вторая страна",
            "Ni no Kuni",
            2019,
        ),
        // Две: третья часть — английское название, оригинал — первая латиница.
        (
            "[uni] Вампир не умеет правильно сосать / Chanto Suenai Kyuuketsuki-chan / Li'l Miss Vampire [TV][2024, комедия]",
            "Вампир не умеет правильно сосать",
            "Chanto Suenai Kyuuketsuki-chan",
            2024,
        ),
        // Три: второе русское название перед ромадзи.
        (
            "[rus] Туалетный мальчик Ханако / Ханако после школы / Jibaku Shounen Hanako-kun / Houkago Shounen Hanako-kun [TV][2020, мистика]",
            "Туалетный мальчик Ханако",
            "Jibaku Shounen Hanako-kun",
            2020,
        ),
        (
            "[uni] P-15 / R-15 [TV+OVA][2011, комедия, школа, этти]",
            "P-15",
            "R-15",
            2011,
        ),
        ("[psp] Хёка / Hyouka", "Хёка", "Hyouka", 0),
    ];
    for (title, name, original, year) in cases {
        assert_eq!(
            anibelka::parse_title(title),
            (name.to_string(), original.to_string(), year),
            "{title}"
        );
    }
    assert_eq!(anibelka::category_tag("[uni] X"), "uni");
}

#[test]
fn parse_ru_date() {
    let got = anibelka::parse_ru_date("23 июл 2026, 08:56", &moscow()).unwrap();
    assert_eq!(gotime::format_rfc3339_nano(got), "2026-07-23T05:56:00Z");
    for bad in ["вчера", "", "32 abc 2026"] {
        assert!(anibelka::parse_ru_date(bad, &moscow()).is_none(), "{bad}");
    }
    for mon in [
        "янв", "фев", "мар", "апр", "май", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
    ] {
        assert!(
            anibelka::parse_ru_date(&format!("01 {mon} 2026, 00:00"), &moscow()).is_some(),
            "{mon}"
        );
    }
    // Как time.Date: 31 ноября — это 1 декабря; NBSP и лишние пробелы не мешают.
    let d = anibelka::parse_ru_date("31\u{a0}ноя  2026", &moscow()).unwrap();
    assert_eq!(gotime::format_rfc3339_nano(d), "2026-11-30T21:00:00Z");
}

#[test]
fn last_page_from_html() {
    // Снимок списка листается до start=600, то есть до страницы 40.
    assert_eq!(
        anibelka::last_page_from_html(&fixture("forum_f33.html")),
        40
    );
    assert_eq!(
        anibelka::last_page_from_html("<html>no pagination</html>"),
        0
    );
}

#[test]
fn build_torrent() {
    let it = ListingItem {
        topic_id: "1849".into(),
        title: "[rus] Фермерская жизнь в ином мире / Isekai Nonbiri Nouka [2TV][2023-2026, повседневность]".into(),
    };
    let info = TopicInfo {
        torrent_id: "7316".into(),
        size_name: "4.75 ГБ".into(),
        sid: 5,
        pir: 0,
        create_time: GoTime::from_unix(1_784_786_160, 0),
    };
    let magnet = "magnet:?xt=urn:btih:a2e092da06e84fe18b9dc5ca20bf5cc896fceaeb";
    let rec = anibelka::build_torrent("https://anibelka.com", &it, &info, magnet, "").unwrap();
    assert_eq!(
        serde_json::Value::Object(rec),
        json!({
            "trackerName": "anibelka",
            "types": ["anime"],
            "url": "https://anibelka.com/viewtopic.php?t=1849",
            "title": it.title,
            "sid": 5,
            "sizeName": "4.75 ГБ",
            "magnet": magnet,
            "createTime": "2026-07-23T05:56:00Z",
            "name": "Фермерская жизнь в ином мире",
            "originalname": "Isekai Nonbiri Nouka",
            "relased": 2023,
            "_sn": "фермерскаяжизньвиноммире",
            "_so": "isekainonbirinouka",
        })
    );
    // Запись без magnet бесполезна и не сохраняется.
    assert!(anibelka::build_torrent("https://anibelka.com", &it, &info, "", "").is_none());
}

/// Парсер должен оставаться анонимным: файл, скачанный под учётной записью,
/// несёт личный passkey, который ушёл бы в каждый magnet.
#[test]
fn no_login_is_used() {
    let src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/anibelka.rs"))
            .unwrap();
    for forbidden in [
        "take_login",
        "ucp.php?mode=login",
        "login.u",
        "login.p",
        ".login",
    ] {
        assert!(!src.contains(forbidden), "parser references {forbidden:?}");
    }
}

// ---------------------------------------------------------------- обход

/// Служба браузера, которая не должна понадобиться: anibelka без Cloudflare.
struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("anibelka must not need the browser");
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
    hits: Mutex<HashMap<String, usize>>,
    torrents: AtomicUsize,
}

impl Site {
    fn hit(&self, key: String) {
        *self.hits.lock().unwrap().entry(key).or_default() += 1;
    }
    fn hits(&self, key: &str) -> usize {
        self.hits.lock().unwrap().get(key).copied().unwrap_or(0)
    }
}

/// `.torrent` с именем по id: у каждого свой infohash.
fn torrent_file(id: &str) -> Vec<u8> {
    let name = format!("anime-{id}.mkv");
    format!(
        "d8:announce13:http://t/annc4:infod6:lengthi1e4:name{}:{name}ee",
        name.len()
    )
    .into_bytes()
}

async fn serve_site(site: Arc<Site>) -> String {
    use axum::routing::get;
    type Q = Query<HashMap<String, String>>;
    async fn forum(State(s): State<Arc<Site>>, Query(q): Q) -> axum::response::Html<String> {
        let f = q.get("f").cloned().unwrap_or_default();
        s.hit(format!("forum {f} {}", q.get("start").map_or("0", |v| v)));
        if f == "33" && !q.contains_key("start") {
            axum::response::Html(fixture("forum_f33.html"))
        } else {
            axum::response::Html("<html>пусто</html>".into())
        }
    }
    async fn topic(State(s): State<Arc<Site>>, Query(q): Q) -> axum::response::Html<String> {
        let t = q.get("t").cloned().unwrap_or_default();
        s.hit(format!("topic {t}"));
        // У каждой темы свой торрент: id подставляется в ссылку снимка.
        let page =
            fixture("topic_rus.html").replace("file.php?id=7316", &format!("file.php?id=9{t}"));
        axum::response::Html(page)
    }
    async fn download(State(s): State<Arc<Site>>, Query(q): Q) -> Vec<u8> {
        s.torrents.fetch_add(1, Ordering::SeqCst);
        torrent_file(q.get("id").map_or("", |v| v))
    }
    let app = axum::Router::new()
        .route("/viewforum.php", get(forum))
        .route("/viewtopic.php", get(topic))
        .route("/download/file.php", get(download))
        .with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn setup(host: &str, data: &Path) -> (Arc<Cron>, Arc<Db>) {
    let mut cfg = ulov_config::Config::defaults();
    cfg.trackers.anibelka.host = format!("{host}/");
    cfg.trackers.anibelka.parse_delay = 0;
    cfg.log_parsers = true;
    cfg.trackers.anibelka.log = true;
    let db = Arc::new(Db::new(cfg.clone(), data));
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    (Cron::new(cfg, db.clone(), fetcher, data), db)
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    (dir, data)
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_end_to_end() {
    let site = Arc::new(Site::default());
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let (cron, db) = setup(&host, &data);
    let items = anibelka::parse_listing_html(&fixture("forum_f33.html"));

    // parse: страница 0 всех разделов, каждая тема и её торрент — по разу.
    let r = cron
        .run("anibelka", "parse", &parse_query("page=0"))
        .await
        .unwrap();
    let n = items.len();
    assert_eq!(r.status, 200, "{:?}", r.body);
    assert_eq!(
        r.body,
        json!({"status": "ok", "fetched": n, "added": n, "updated": 0, "skipped": 0, "failed": 0,
            "text": format!("fetched={n} +{n} ~0 =0 failed=0")})
    );
    for sec in SECTIONS {
        assert_eq!(site.hits(&format!("forum {} 0", sec.id)), 1);
    }
    assert_eq!(site.hits("topic 1849"), 1);
    assert_eq!(site.torrents.load(Ordering::SeqCst), n);

    // Запись в базе: поля парсера, magnet из файла, вычисляемые поля save_bucket.
    let key = ulov_filedb::name_to_hash("Фермерская жизнь в ином мире", "Isekai Nonbiri Nouka");
    let bucket = db.open_read(&key).unwrap();
    let rec = bucket[&format!("{host}/viewtopic.php?t=1849")]
        .as_ref()
        .unwrap();
    let magnet = ulov_cron::torrent::torrent_to_magnet(&torrent_file("91849")).unwrap();
    assert_eq!(rec["magnet"], json!(magnet));
    assert!(
        magnet.ends_with("&dn=anime-91849.mkv&tr=http%3A%2F%2Ft%2Fannc"),
        "{magnet}"
    );
    assert_eq!(rec["sizeName"], json!("4.75 ГБ"));
    assert_eq!(rec["size"], json!(5_100_273_664i64));
    assert_eq!(rec["createTime"], json!("2026-07-23T05:56:00Z"));
    assert_eq!(rec["quality"], json!(480));
    assert_eq!(rec["types"], json!(["anime"]));
    let log = std::fs::read_to_string(data.join("log/anibelka.log")).unwrap();
    assert_eq!(log.lines().count(), n);

    // Повтор: ничего не изменилось.
    let r = cron
        .run("anibelka", "parse", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(
        (r.body["added"].clone(), r.body["skipped"].clone()),
        (json!(0), json!(n))
    );

    // updatetasksparse: у раздела 33 страницы 0..=40, у остальных — нулевая.
    let r = cron
        .run("anibelka", "updatetasksparse", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(r.body, json!({"status": "ok", "sections": 5, "pages": 45}));
    let tasks = cycle::load_tasks(&cycle::tasks_path(&data, "anibelka")).unwrap();
    assert_eq!(tasks["33"].len(), 41);
    assert_eq!(tasks["33"][40].page, 40);

    // parsealltask: все 45 страниц, каждая закрыта в цикле.
    let r = cron
        .run("anibelka", "parsealltask", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(r.body, json!({"status": "ok"}));
    assert_eq!(site.hits("forum 33 600"), 1);
    let c = cycle::load_cycle(&cycle::cycle_path(&data, "anibelka")).unwrap();
    let tasks = cycle::load_tasks(&cycle::tasks_path(&data, "anibelka")).unwrap();
    assert!(
        tasks
            .values()
            .flatten()
            .all(|t| t.cycle_id == c.cycle_id && t.updated_today())
    );
    assert_eq!(c.map_count, 45);

    // parselatest с pages=2: страницы 0 и 1 каждого раздела.
    let r = cron
        .run("anibelka", "parselatest", &parse_query("pages=2"))
        .await
        .unwrap();
    assert_eq!(r.body, json!({"status": "ok"}));
    assert_eq!(site.hits("forum 32 15"), 1);

    assert!(
        cron.run("anibelka", "nope", &parse_query(""))
            .await
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_and_unconfigured() {
    let (_dir, data) = tmp();
    let (cron, _) = setup("", &data);
    let r = cron
        .run("anibelka", "parse", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(r.body["status"], json!("config missing"));

    let site = Arc::new(Site::default());
    let host = serve_site(site.clone()).await;
    let (cron, _) = setup(&host, &data);
    let mut cfg = cron.ctx().config().as_ref().clone();
    cfg.disable_trackers = vec![" AniBelka ".into()];
    cron.update_config(cfg);
    let r = cron
        .run("anibelka", "parse", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(r.body["status"], json!("disabled"));
    assert_eq!(site.hits("forum 33 0"), 0);
}

/// `parse` и `parsealltask` делят один флаг: второй обход отвечает `work`.
#[tokio::test(flavor = "multi_thread")]
async fn one_crawl_at_a_time() {
    let site = Arc::new(Site::default());
    let host = serve_site(site.clone()).await;
    let (_dir, data) = tmp();
    let (cron, _) = setup(&host, &data);
    let mut cfg = cron.ctx().config().as_ref().clone();
    cfg.trackers.anibelka.parse_delay = 300;
    cron.update_config(cfg);
    let c2 = cron.clone();
    let first = tokio::spawn(async move { c2.run("anibelka", "parse", &parse_query("")).await });
    // Флаг занятости ставится до первого запроса к сайту: по нему видно, что
    // обход уже идёт, как бы поздно под нагрузкой ни началась его задача.
    while site.hits.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let r = cron
        .run("anibelka", "parsealltask", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(r.body, json!({"status": "work"}));
    let r = cron
        .run("anibelka", "parse", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(r.body["status"], json!("work"));
    first.abort();
}

/// Сверка с настоящим парсером jacred-go (tools/cron-golden): тот же сайт,
/// два `parse` подряд, затем все бакеты базы.
#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut golden: serde_json::Value = serde_json::from_slice(
        &std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/anibelka.json"))
            .unwrap(),
    )
    .unwrap();
    voices::translate("anibelka", &mut golden);
    let site = Arc::new(Site::default());
    let host = serve_site(site).await;
    let (_dir, data) = tmp();
    let (cron, db) = setup(&host, &data);
    for run in ["first", "second"] {
        let r = cron
            .run("anibelka", "parse", &parse_query("page=0"))
            .await
            .unwrap();
        let mut got = r.body.clone();
        got.as_object_mut().unwrap().remove("text");
        assert_eq!(got, golden[run], "{run}");
    }
    let db2 = db.clone();
    tokio::task::spawn_blocking(move || db2.save_changes_to_file_now().unwrap())
        .await
        .unwrap();
    let mut buckets = serde_json::Map::new();
    for key in db.master_entries().into_keys() {
        let b = db.open_read_no_cache(&key).unwrap();
        let raw = serde_json::to_string(&b)
            .unwrap()
            .replace(&host, "http://HOST");
        let mut rows: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&raw).unwrap();
        for row in rows.values_mut() {
            if row["updateTime"].as_str().is_some_and(|u| !u.is_empty()) {
                row["updateTime"] = json!("<now>");
            }
        }
        buckets.insert(key, serde_json::Value::Object(rows));
    }
    let want = golden["buckets"].as_object().unwrap();
    assert_eq!(buckets.len(), want.len());
    for (key, rows) in want {
        assert_eq!(buckets.get(key), Some(rows), "bucket {key}");
    }
}
