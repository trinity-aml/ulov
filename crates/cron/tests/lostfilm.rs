//! lostfilm: все пять операций против поддельного сайта (синтетика в UTF-8)
//! и сверка с настоящим Go-парсером (`tests/golden/lostfilm.json`,
//! `tools/cron-golden/lostfilm.go`): ответы, запросы (адрес, кука и
//! отсутствующий Referer), журнал, база и время бакетов в индексе.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, name_to_hash};

#[path = "support/pauses.rs"]
mod pauses;
use pauses::pages_and_pauses;

fn fixture(name: &str, host: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lostfilm")
        .join(name);
    let raw = std::fs::read(path).ok()?;
    let authority = host
        .strip_prefix("http://")
        .or_else(|| host.strip_prefix("https://"))
        .unwrap_or(host);
    Some(
        String::from_utf8(raw)
            .unwrap()
            .replace("%HOST%", host)
            .replace("%AUTHORITY%", authority)
            .into_bytes(),
    )
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/lostfilm.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("lostfilm must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct Site {
    host: String,
    phase: &'static str,
    requests: Vec<Value>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
    /// Запросы вперемешку с паузами (`delays_like_go`).
    pauses: Arc<PauseLog>,
}

type Shared = Arc<Mutex<Site>>;

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn html(status: StatusCode, body: impl Into<Vec<u8>>) -> Response {
    (
        status,
        [("content-type", "text/html; charset=utf-8")],
        body.into(),
    )
        .into_response()
}

fn torrent(id: &str) -> Vec<u8> {
    let announce = "http://tracker.example/announce";
    let name = format!("lostfilm-{id}.mkv");
    format!(
        "d8:announce{}:{announce}4:infod6:lengthi{id}000e4:name{}:{name}ee",
        announce.len(),
        name.len()
    )
    .into_bytes()
}

fn page(site: &Site, name: &str) -> Response {
    match fixture(name, &site.host) {
        Some(body) => html(StatusCode::OK, body),
        None => (StatusCode::NOT_FOUND, format!("missing fixture {name}\n")).into_response(),
    }
}

async fn handle(State(site): State<Shared>, uri: Uri, headers: HeaderMap) -> Response {
    let target = uri.path_and_query().unwrap().as_str().to_string();
    let (phase, held, host) = {
        let mut state = site.lock().unwrap();
        state.pauses.request(target.as_str());
        state.requests.push(json!({
            "uri": target,
            "cookie": header(&headers, "cookie"),
            "referer": header(&headers, "referer"),
        }));
        (state.phase, state.held.take(), state.host.clone())
    };
    if let Some((held, release)) = held {
        held.notify_one();
        release.notified().await;
    }

    let query = parse_query(uri.query().unwrap_or(""));
    let path = uri.path();
    if path == "/" && query.get("id") == "query_only" {
        return page(&site.lock().unwrap(), "v_query_only.html");
    }
    if path == "/" {
        if phase == "probe503" {
            return html(StatusCode::SERVICE_UNAVAILABLE, "probe unavailable");
        }
        let name = if header(&headers, "cookie") == "lf_session=live" {
            "home_member.html"
        } else {
            "home_guest.html"
        };
        return page(&site.lock().unwrap(), name);
    }
    if path == "/new/" {
        if phase == "nomark" {
            return html(
                StatusCode::OK,
                "<html><head><title>Техработы</title></head><body>maintenance</body></html>",
            );
        }
        let name = match phase {
            "changed" => "changed_episode.html",
            "broken" => "broken_episode.html",
            _ => "list_episode.html",
        };
        return page(&site.lock().unwrap(), name);
    }
    if path == "/new/page_2" {
        if phase == "status" {
            return html(StatusCode::SERVICE_UNAVAILABLE, "listing unavailable");
        }
        return page(&site.lock().unwrap(), "list_new_movie.html");
    }
    if path == "/new/page_3" {
        return page(&site.lock().unwrap(), "list_hor_breaker.html");
    }
    if path == "/new/page_4" {
        return page(&site.lock().unwrap(), "list_empty.html");
    }

    if path == "/series/pack_show/seasons/" && phase == "nomark" {
        return html(StatusCode::OK, "<html><body>no mark</body></html>");
    }
    let episode = match path {
        "/series/alpha_show/season_1/episode_1/" => Some("episode_alpha.html"),
        "/series/beta_show/season_2/episode_3/" => Some("episode_beta.html"),
        "/series/gamma_show/season_3/episode_4/" => Some("episode_gamma.html"),
        "/series/delta_show/season_4/episode_5/" => Some("episode_delta.html"),
        "/series/epsilon_show/season_5/episode_6/" => Some("episode_epsilon.html"),
        "/series/no_magnet/season_6/episode_7/" => Some("episode_no_magnet.html"),
        "/series/bad_clock/season_9/episode_10/" => Some("episode_bad_clock.html"),
        "/series/new_movie/" => Some("episode_new_movie.html"),
        "/series/_lead_/" => Some("episode_new_movie.html"),
        "/series/dup_ru/" => Some("episode_new_movie.html"),
        "/series/bad_date/" => Some("episode_bad_date.html"),
        "/series/hor_show/" => Some("episode_hor.html"),
        "/series/broken/season_1/episode_1/" => Some("episode_broken.html"),
        "/series/pack_show/seasons/" => Some("season_pack.html"),
        "/series/norel_show/seasons/" => Some("episode_hor.html"),
        "/series/play_show/seasons/" => Some("seasons_play.html"),
        "/movies/movie_direct/" => Some("movie_direct.html"),
        "/movies/movie_search/" => Some("movie_search.html"),
        "/movies/movie_three/" => Some("movie_three.html"),
        "/movies/movie_short/" => Some("movie_short.html"),
        _ => None,
    };
    if let Some(name) = episode {
        return page(&site.lock().unwrap(), name);
    }

    if path == "/v_search.php" {
        let name = match query.get("a").as_str() {
            "101001001" => Some("search_absolute_path.html"),
            "202002003" => Some("search_relative_path.html"),
            "303003004" => Some("search_scheme_relative.html"),
            "404004005" => Some("search_query_only.html"),
            "505005006" => Some("search_absolute_http.html"),
            "606006007" => Some("v_no_magnet.html"),
            "707007008" => Some("v_bad_date.html"),
            "808008009" => Some("v_new_movie.html"),
            "909009010" => Some("v_bad_date.html"),
            "111011012" => Some("v_hor.html"),
            "121012013" => Some("v_broken.html"),
            "88" | "880088" | "8000088" => Some("search_movie.html"),
            "777001999" => Some("v_season_one.html"),
            "777002999" => Some("v_season_two.html"),
            "777004999" => Some("v_no_magnet.html"),
            _ => None,
        };
        if let Some(name) = name {
            return page(&site.lock().unwrap(), name);
        }
    }
    if path == "/V/" {
        let name = match query.get("id").as_str() {
            "absolute_path" => Some("v_absolute_path.html"),
            "relative_path" => Some("v_relative_path.html"),
            "scheme_relative" => Some("v_scheme_relative.html"),
            "query_only" => Some("v_query_only.html"),
            "absolute_http" => Some("v_absolute_http.html"),
            "no_magnet" => Some("v_no_magnet.html"),
            "new_movie" => Some("v_new_movie.html"),
            "bad_date" => Some("v_bad_date.html"),
            "hor" => Some("v_hor.html"),
            "broken" => Some("v_broken.html"),
            "movie_direct" => Some("v_movie_direct.html"),
            "movie_search" => Some("v_movie_search.html"),
            "season_one" => Some("v_season_one.html"),
            "season_two" => Some("v_season_two.html"),
            _ => None,
        };
        if let Some(name) = name {
            return page(&site.lock().unwrap(), name);
        }
    }
    if path == "/torrent/status.torrent" {
        return (StatusCode::SERVICE_UNAVAILABLE, torrent("999")).into_response();
    }
    if let Some(id) = path
        .strip_prefix("/torrent/")
        .and_then(|rest| rest.strip_suffix(".torrent"))
        .filter(|id| id.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return (
            StatusCode::OK,
            [("content-type", "application/x-bittorrent")],
            torrent(id),
        )
            .into_response();
    }

    (
        StatusCode::NOT_FOUND,
        format!("not found: {host}{target}\n"),
    )
        .into_response()
}

async fn serve_site(site: Shared) -> String {
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let host = format!("http://{address}");
    site.lock().unwrap().host = host.clone();
    host
}

fn config(host: &str, cookie: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.lostfilm;
    ts.host = host.into();
    ts.cookie = cookie.into();
    ts.parse_delay = 0;
    ts.log = true;
    cfg.log_parsers = true;
    cfg
}

fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> Arc<Cron> {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    Cron::new(cfg, db.clone(), fetcher, data)
}

async fn reply(cron: &Cron, op: &str, query: &str) -> Value {
    let response = cron.run("lostfilm", op, &parse_query(query)).await.unwrap();
    let mut body = response.body;
    body["code"] = json!(response.status);
    body
}

fn mask_time(value: &str, start: GoTime) -> Value {
    match gotime::parse_rfc3339_strict(value) {
        Some(time) if time >= start => json!("<now>"),
        _ => json!(value),
    }
}

fn dump(db: &Arc<Db>, start: GoTime) -> (Value, Value) {
    db.save_changes_to_file_now().unwrap();
    let mut buckets = serde_json::Map::new();
    let mut index = serde_json::Map::new();
    for (key, info) in db.master_entries() {
        let when = gotime::format_rfc3339_nano(info.update_time);
        index.insert(key.clone(), mask_time(&when, start));
        let bucket = db.open_read_no_cache(&key).unwrap();
        let mut rows: serde_json::Map<String, Value> =
            serde_json::from_value(serde_json::to_value(&bucket).unwrap()).unwrap();
        for row in rows.values_mut() {
            for field in ["createTime", "updateTime"] {
                if let Some(value) = row.get(field).and_then(Value::as_str).map(str::to_string) {
                    row[field] = mask_time(&value, start);
                }
            }
            for field in ["voices", "languages"] {
                if let Some(values) = row.get_mut(field).and_then(Value::as_array_mut) {
                    values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                }
            }
            if let Some(values) = row.get_mut("seasons").and_then(Value::as_array_mut) {
                values.sort_by_key(Value::as_i64);
            }
        }
        buckets.insert(key, Value::Object(rows));
    }
    (Value::Object(buckets), Value::Object(index))
}

/// Сегодняшняя дата и текущий год — как `lostfilmMaskToday` в генераторе:
/// неверная дата в списке («31.02.2020») — «сейчас», и год попадает в
/// название, `relased` и `dateStr`. В синтетике текущего года нет.
fn mask_today(text: &str) -> String {
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC);
    let year = now.year().to_string();
    let text = text.replace(&now.strftime("%d.%m.%Y").to_string(), "<today>");
    let text = ulov_cron::goregex::re(&format!(r":{year}([,}}\]])"))
        .replace_all(&text, r#":"<year>"$1"#)
        .into_owned();
    ulov_cron::goregex::re(&format!(r"\b{year}\b"))
        .replace_all(&text, "<year>")
        .into_owned()
}

/// Ошибки файловой системы и отказа соединения содержат разные системные
/// формулировки в Go и Rust; контракт здесь — маршрут, HTTP-код и статус.
fn normalize_errors(value: &mut Value, work: &Path) {
    if let Some(error) = value["broken"]["error"].as_str() {
        let error = error.replace(&work.display().to_string(), "WORK");
        let path = error
            .split([' ', ':'])
            .find(|word| word.starts_with("WORK/fdb/"))
            .unwrap_or_default();
        value["broken"]["error"] = json!(path);
    }
    if value["down"].get("error").is_some() {
        value["down"]["error"] = json!("<connection refused>");
    }
}

fn sort_requests(value: &mut Value) {
    let Some(groups) = value.get_mut("requests").and_then(Value::as_object_mut) else {
        return;
    };
    for requests in groups.values_mut() {
        let Some(requests) = requests.as_array_mut() else {
            continue;
        };
        requests.sort_by(|a, b| {
            let fields = |value: &Value| {
                ["uri", "cookie", "referer"].map(|field| {
                    value
                        .get(field)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                })
            };
            fields(a).cmp(&fields(b))
        });
    }
}

/// Эталон без адресов трекеров в magnet: Go-шный lostfilm публикует анонс с
/// личным ключом учётной записи, здесь он вырезается (осознанное отличие).
fn without_trackers(rows: &Value) -> Value {
    let mut rows = rows.clone();
    for row in rows.as_object_mut().unwrap().values_mut() {
        if let Some(m) = row["magnet"].as_str() {
            let cut = m.find("&tr=").unwrap_or(m.len());
            row["magnet"] = json!(m[..cut].to_string());
        }
    }
    rows
}

#[test]
fn golden_magnets_carry_trackers() {
    // Иначе `without_trackers` ничего бы не вырезал.
    let golden = golden();
    let magnets: Vec<&str> = golden["buckets"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|b| b.as_object().unwrap().values())
        .map(|r| r["magnet"].as_str().unwrap())
        .collect();
    assert!(magnets.len() > 10);
    assert!(magnets.iter().all(|m| m.contains("&tr=")));
}

fn compare(want: &Value, got: &Value) {
    let (want, got) = (want.as_object().unwrap(), got.as_object().unwrap());
    let keys: BTreeSet<&String> = want.keys().chain(got.keys()).collect();
    for key in keys {
        // Таблицу Go-шного absURL сверяет юнит-тест `abs_url_matches_go_net_url`.
        if key == "absurl" {
            continue;
        }
        if key == "buckets" || key == "requests" {
            let (want_groups, got_groups) = (
                want[key].as_object().unwrap(),
                got[key].as_object().unwrap(),
            );
            let groups: BTreeSet<&String> = want_groups.keys().chain(got_groups.keys()).collect();
            for group in groups {
                let want_group = want_groups.get(group).map(|rows| {
                    if key == "buckets" {
                        without_trackers(rows)
                    } else {
                        rows.clone()
                    }
                });
                assert_eq!(got_groups.get(group), want_group.as_ref(), "{key} {group}");
            }
        } else {
            assert_eq!(got.get(key), want.get(key), "{key}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let mut want = golden();
    let site: Shared = Arc::new(Mutex::new(Site {
        host: String::new(),
        phase: "normal",
        requests: Vec::new(),
        held: None,
        pauses: Arc::default(),
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    let cfg = config(&host, "lf_session=live");
    let db = Arc::new(Db::new(cfg.clone(), &work));
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let take = || {
        let requests = std::mem::take(&mut site.lock().unwrap().requests);
        if requests.is_empty() {
            Value::Null
        } else {
            Value::Array(requests)
        }
    };
    macro_rules! run {
        ($name:expr, $cron:expr, $op:expr, $query:expr) => {{
            got.insert($name.into(), reply(&$cron, $op, $query).await);
            requests.insert($name.into(), take());
        }};
    }

    let cron = setup(cfg.clone(), &db, &work);
    for op in [
        "parse",
        "parsepages",
        "parseseasonpacks",
        "verifypage",
        "stats",
    ] {
        assert!(cron.has_route("lostfilm", op), "{op}");
    }
    for op in ["updatetasksparse", "parsealltask", "parselatest"] {
        assert!(!cron.has_route("lostfilm", op), "{op}");
        assert!(
            cron.run("lostfilm", op, &parse_query("")).await.is_none(),
            "{op}"
        );
    }

    run!(
        "conf",
        setup(config("", "lf_session=live"), &db, &work),
        "parse",
        ""
    );
    run!(
        "no_cookie",
        setup(config(&host, ""), &db, &work),
        "parse",
        ""
    );
    run!(
        "dead_cookie",
        setup(config(&host, "lf_session=dead"), &db, &work),
        "parse",
        ""
    );

    run!("first", cron, "parse", "");
    run!("second", cron, "parse", "");

    // Правки базы: у «Гамма Шоу» и «Дельта» свой updateTime (у «Дельта» — без
    // зоны) и sid 0. Следующий прогон берёт их из кэша, меняет только sid, и
    // время бакета — fileTime: updateTime, а у «Дельта» — createTime.
    for (name, original, path, update) in [
        (
            "Гамма Шоу",
            "Gamma Show",
            "/series/gamma_show/season_3/episode_4/",
            "2019-05-05T00:00:00Z",
        ),
        (
            "Дельта",
            "Delta Show",
            "/series/delta_show/season_4/episode_5/",
            "2019-06-06T00:00:00",
        ),
    ] {
        let key = name_to_hash(name, original);
        let mut bucket = db.open_read(&key).unwrap();
        let url = format!("{host}{path}");
        let mut row = bucket[&url].as_deref().unwrap().clone();
        row.insert("updateTime".into(), json!(update));
        row.insert("sid".into(), json!(0));
        bucket.insert(url, Some(row.into()));
        db.save_bucket(&key, bucket, GoTime::now());
    }
    run!("pages", cron, "parsepages", "pageFrom=0&pageTo=2");
    // pageTo больше числа страниц — до последней.
    run!("pages_past", cron, "parsepages", "pageFrom=3&pageTo=9");

    site.lock().unwrap().phase = "changed";
    run!("changed", cron, "parse", "");

    // Ключ до этого не открывался: каталог на месте bz-файла делает бакет
    // нечитаемым одинаково для настоящего Go-парсера и Rust-порта.
    std::fs::create_dir_all(db.path_db(&name_to_hash("Сломанный", "Broken"))).unwrap();
    site.lock().unwrap().phase = "broken";
    run!("broken", cron, "parse", "");
    site.lock().unwrap().phase = "normal";

    run!("season_required", cron, "parseseasonpacks", "");
    run!("season", cron, "parseseasonpacks", "series=pack_show");
    run!("verify_all", cron, "verifypage", "");
    run!("verify_filtered", cron, "verifypage", "series=alpha+show");
    run!(
        "verify_words",
        cron,
        "verifypage",
        "series=+%D0%91%D0%B5%D0%B7+%D0%9C%D0%B0%D0%B3%D0%BD%D0%B8%D1%82%D0%B0+"
    );
    run!("stats", cron, "stats", "");

    // parse и parseseasonpacks делят один busy-флаг; запрос держится на
    // authorize-probe, поэтому второй запуск не успевает обратиться к сайту.
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    site.lock().unwrap().held = Some((held.clone(), release.clone()));
    let first = {
        let cron = cron.clone();
        tokio::spawn(async move { reply(&cron, "parse", "").await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&cron, "parse", "").await);
    requests.insert("busy".into(), take());
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    requests.insert("held".into(), take());

    // Ошибка probe не доказывает отказ cookie: обход продолжается. Ошибка
    // следующей страницы уже обрывает parse с накопленными счётчиками.
    site.lock().unwrap().phase = "probe503";
    run!("probe_status", cron, "parse", "");
    site.lock().unwrap().phase = "status";
    run!("page_status", cron, "parse", "");
    site.lock().unwrap().phase = "normal";

    run!(
        "down",
        setup(config("http://127.0.0.1:1", "lf_session=live"), &db, &work),
        "parse",
        ""
    );

    // Без метки LostFilm.TV, трекер отключён, хост не настроен, полные сезоны
    // без даты и без страницы.
    site.lock().unwrap().phase = "nomark";
    run!("nomark", cron, "parse", "");
    run!("nomark_verify", cron, "verifypage", "");
    run!(
        "nomark_season",
        cron,
        "parseseasonpacks",
        "series=pack_show"
    );
    site.lock().unwrap().phase = "normal";
    let mut off = config(&host, "lf_session=live");
    off.disable_trackers = vec![" LostFilm ".into()];
    run!("disabled", setup(off, &db, &work), "parse", "");
    let no_host = setup(config(" ", "lf_session=live"), &db, &work);
    run!("conf_verify", no_host, "verifypage", "");
    run!(
        "conf_season",
        no_host,
        "parseseasonpacks",
        "series=pack_show"
    );
    run!(
        "season_norel",
        cron,
        "parseseasonpacks",
        "series=%2Fnorel_show%2F"
    );
    run!(
        "season_missing",
        cron,
        "parseseasonpacks",
        "series=missing_show"
    );
    run!(
        "season_dead",
        setup(config(&host, "lf_session=dead"), &db, &work),
        "parseseasonpacks",
        "series=pack_show"
    );

    let log = std::fs::read_to_string(work.join("log/lostfilm.log")).unwrap();
    let mut lines: Vec<String> = log
        .trim()
        .split('\n')
        .map(|line| {
            line.split_once(" | ")
                .map_or(line, |(_, rest)| rest)
                .to_string()
        })
        .collect();
    lines.sort();
    got.insert("requests".into(), Value::Object(requests));
    got.insert("log".into(), json!(lines));
    let (buckets, index) = dump(&db, start);
    got.insert("buckets".into(), buckets);
    got.insert("index".into(), index);

    let mut got: Value = serde_json::from_str(&mask_today(
        &Value::Object(got).to_string().replace(&host, "http://HOST"),
    ))
    .unwrap();

    // Все пять форм ссылки дошли до fake-site. И Go, и Rust намеренно не
    // передают Referer, хотя внутренние функции принимают этот параметр.
    let first_requests = got["requests"]["first"].as_array().unwrap();
    for uri in [
        "/V/?id=absolute_path&amp;s=1",
        "/V/?id=relative_path&s=2",
        "/V/?id=scheme_relative&s=3",
        "/?id=query_only&amp;s=4",
        "/V/?id=absolute_http&s=5",
    ] {
        assert!(
            first_requests.iter().any(|request| request["uri"] == uri),
            "absURL request {uri}"
        );
    }
    assert!(
        got["requests"]
            .as_object()
            .unwrap()
            .values()
            .filter_map(Value::as_array)
            .flatten()
            .all(|request| request["referer"] == "")
    );

    normalize_errors(&mut got, &work);
    normalize_errors(&mut want, Path::new("WORK"));
    sort_requests(&mut got);
    sort_requests(&mut want);
    compare(&want, &got);
}

/// `parseDelay` — перед каждой страницей диапазона, кроме первой, как в Go:
/// `page > pageFrom`. Перед пробой главной и первой страницей паузы нет.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    let site: Shared = Arc::new(Mutex::new(Site {
        host: String::new(),
        phase: "normal",
        requests: Vec::new(),
        held: None,
        pauses: Arc::default(),
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&host, "lf_session=live");
    cfg.trackers.lostfilm.parse_delay = 400;
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());

    let log = site.lock().unwrap().pauses.clone();
    cron.ctx().record_pauses(log.clone());

    for (from, pages) in [
        (4, &["/new/page_4"][..]),
        (3, &["/new/page_3", "pause 400", "/new/page_4"]),
        (
            2,
            &[
                "/new/page_2",
                "pause 400",
                "/new/page_3",
                "pause 400",
                "/new/page_4",
            ],
        ),
        // Страница 1 уже скачана ради пейджера.
        (1, &["pause 400", "/new/page_2"]),
    ] {
        let to = if from == 1 { 2 } else { 4 };
        let query = format!("pageFrom={from}&pageTo={to}");
        let r = reply(&cron, "parsepages", &query).await;
        assert_eq!(r["parsedPages"], to - from + 1, "{r}");
        let got = pages_and_pauses(log.take(), |l| l == "/" || l.starts_with("/new/"));
        // Проба главной и пейджер.
        assert_eq!(got[..2], ["/", "/new/"], "{from}");
        assert_eq!(got[2..], *pages, "{from}");
    }
}

/// Полные сезоны в нынешней разметке сайта — расширение: Go-шный
/// `ParseSeasonPacks` на такой странице отвечает «no relased» (живой прогон
/// 2026-12-22), поэтому эталона нет, и итог сверяется здесь.
#[tokio::test(flavor = "multi_thread")]
async fn season_packs_on_the_current_markup() {
    let site: Shared = Arc::new(Mutex::new(Site {
        host: String::new(),
        phase: "normal",
        requests: Vec::new(),
        held: None,
        pauses: Arc::default(),
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&host, "lf_session=live");
    let db = Arc::new(Db::new(cfg.clone(), root.path()));
    let cron = setup(cfg, &db, root.path());
    let uris = || -> Vec<String> {
        std::mem::take(&mut site.lock().unwrap().requests)
            .into_iter()
            .map(|r| r["uri"].as_str().unwrap().to_string())
            .collect()
    };

    let r = reply(&cron, "parseseasonpacks", "series=%2Fplay_show%2F").await;
    assert_eq!(r, json!({"status": "ok", "code": 200}));
    assert_eq!(
        uris(),
        [
            "/",
            "/series/play_show/seasons/",
            "/v_search.php?a=777002999",
            "/torrent/303.torrent",
            "/v_search.php?a=777001999",
            "/torrent/301.torrent",
            "/torrent/302.torrent",
            "/v_search.php?a=777004999",
        ]
    );

    let key = name_to_hash("Игра & Шоу", "Play: Show");
    let bucket = db.open_read(&key).unwrap();
    let rows: Vec<(String, String, String, i64, String)> = bucket
        .values()
        .map(|t| {
            let t = t.as_ref().unwrap();
            let s = |k: &str| t[k].as_str().unwrap().to_string();
            assert_eq!(s("name"), "Игра & Шоу");
            assert_eq!(s("originalname"), "Play: Show");
            assert_eq!(t["types"], json!(["serial"]));
            assert_eq!(s("createTime"), s("updateTime"));
            let magnet = s("magnet");
            assert!(magnet.starts_with("magnet:?xt=urn:btih:"), "{magnet}");
            assert!(magnet.contains("&dn=lostfilm-"), "{magnet}");
            assert!(!magnet.contains("&tr="), "{magnet}");
            (
                s("url").replace(&host, "HOST"),
                s("title"),
                s("createTime"),
                t["relased"].as_i64().unwrap(),
                s("sizeName"),
            )
        })
        .collect();
    let row = |url: &str, title: &str, time: &str, year: i64, size: &str| {
        (
            url.to_string(),
            title.to_string(),
            time.to_string(),
            year,
            size.to_string(),
        )
    };
    assert_eq!(
        rows,
        [
            row(
                "HOST/series/play_show/season_1/#1080p",
                "Игра & Шоу / Play: Show / 1 сезон (полный сезон) [2019, 1080p]",
                "2019-03-05T00:00:00Z",
                2019,
                "293.95 KB",
            ),
            row(
                "HOST/series/play_show/season_1/#SD",
                "Игра & Шоу / Play: Show / 1 сезон (полный сезон) [2019, SD]",
                "2019-03-05T00:00:00Z",
                2019,
                "294.92 KB",
            ),
            row(
                "HOST/series/play_show/season_2/#720p",
                "Игра & Шоу / Play: Show / 2 сезон (полный сезон) [2022, 720p]",
                "2024-12-27T00:00:00Z",
                2022,
                "295.90 KB",
            ),
        ]
    );

    // Повтор: те же записи, magnet и `.torrent` качаются снова (как у старой
    // разметки), но в базе ничего не меняется.
    let r = reply(&cron, "parseseasonpacks", "series=play_show").await;
    assert_eq!(r, json!({"status": "ok", "code": 200}));
    assert_eq!(uris().len(), 8);
    assert_eq!(db.open_read(&key).unwrap(), bucket);

    // Страница без старой разметки и без пакетов — «no relased», как у Go.
    let r = reply(&cron, "parseseasonpacks", "series=norel_show").await;
    assert_eq!(r, json!({"status": "no relased", "code": 200}));
}
