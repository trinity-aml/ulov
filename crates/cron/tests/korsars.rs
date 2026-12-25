//! korsars: все четыре операции против поддельного трекера со входом
//! (синтетика в UTF-8) и сверка с настоящим Go-парсером
//! (`tests/golden/korsars.json`, `tools/cron-golden/korsars.go`): ответы,
//! запросы (форма входа, кука, Referer), файл задач, сохранённая сессия,
//! журнал, база и время бакетов в индексе.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use ulov_cron::{Cron, PauseLog};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::parse_query;
use ulov_filedb::{Db, name_to_hash};

const LOGIN_FORM: &str = concat!(
    r#"<html><head><title>Korsars</title></head><body>"#,
    r#"<form action="login.php" method="post"><input type="text" name="login_username" value="">"#,
    r#"<input type="password" name="login_password" value=""><input type="checkbox" name="autologin">"#,
    r#"<input type="submit" name="login" value="Вход"></form>"#,
    r#"<div class="side"><input name="login_username"><input name="login_username"></div></body></html>"#
);

const EMPTY_LISTING: &str = concat!(
    r#"<html><head><title>Korsars</title></head><body>"#,
    r#"<div id="logged-in-username">stub-user</div><a href="login.php?logout=1">Выход</a>"#,
    r#"<table class="forumline"><tr><td>Тем нет</td></tr></table></body></html>"#
);

fn fixture(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/korsars")
        .join(name);
    std::fs::read(path).ok()
}

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/korsars.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        panic!("korsars must not start the browser");
    }

    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Состояние поддельного сайта, как `korsarsSite` генератора.
#[derive(Default)]
struct Site {
    phase: &'static str,
    wall: bool,
    issued: usize,
    sessions: HashSet<String>,
    requests: Vec<Value>,
    held: Option<(Arc<Notify>, Arc<Notify>)>,
}

type Shared = Arc<Mutex<Site>>;

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// Значение куки `name` из заголовка `Cookie` (первое, как `r.Cookie`).
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    header(headers, "cookie").split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn html(status: StatusCode, body: impl Into<Vec<u8>>) -> Response {
    (
        status,
        [("content-type", "text/html; charset=utf-8")],
        body.into(),
    )
        .into_response()
}

fn redirect(to: &str) -> Response {
    (StatusCode::FOUND, [("location", to.to_string())]).into_response()
}

async fn login(
    site: Shared,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let target = uri.path_and_query().unwrap().as_str().to_string();
    let cookie = header(&headers, "cookie");
    if method != Method::POST {
        site.lock().unwrap().requests.push(json!({
            "method": "GET", "uri": target, "cookie": cookie,
        }));
        return html(StatusCode::OK, LOGIN_FORM);
    }
    let text = String::from_utf8(body.to_vec()).unwrap();
    let mut s = site.lock().unwrap();
    s.requests.push(json!({
        "method": "POST", "uri": target, "body": text, "cookie": cookie,
        "content-type": header(&headers, "content-type"),
        "referer": header(&headers, "referer"),
    }));
    let form = parse_query(&text);
    if form.get("login_username") == "stub-user"
        && form.get("login_password") == "stub pass&="
        && form.get("autologin") == "1"
        && form.get("login") == "Вход"
    {
        s.issued += 1;
        let value = format!("d{}", s.issued);
        s.sessions.insert(value.clone());
        return Response::builder()
            .status(StatusCode::FOUND)
            .header("location", "/index.php")
            .header("set-cookie", format!("bb_data={value}; Path=/"))
            .header("set-cookie", "bb_t=t; Path=/")
            .body(axum::body::Body::empty())
            .unwrap();
    }
    // Отказ: форма и гостевая кука, но не bb_data.
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/html; charset=utf-8")
        .header("set-cookie", "bb_sid=guest; Path=/")
        .body(axum::body::Body::from(LOGIN_FORM))
        .unwrap()
}

/// Строки без magnet — без ссылки `dl.php`. Go пропускает их в любом случае
/// (нет magnet или размера), а наш парсер скачал бы `.torrent`: это проверяет
/// `torrents_without_vip`.
fn without_downloads(page: Vec<u8>) -> Vec<u8> {
    let page = String::from_utf8(page).unwrap();
    let mut parts = page.split(r#"id="tt-"#);
    let mut out = parts.next().unwrap_or_default().to_string();
    for row in parts {
        out.push_str(r#"id="tt-"#);
        if row.contains(r#"href="magnet:"#) {
            out.push_str(row);
        } else {
            out.push_str(&row.replace("./dl.php", "./no.php"));
        }
    }
    out.into_bytes()
}

async fn handle(
    State(site): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match uri.path() {
        "/login.php" | "/kr/login.php" => return login(site, method, uri, headers, body).await,
        "/viewforum.php" => {}
        _ => return (StatusCode::NOT_FOUND, "404 page not found\n").into_response(),
    }
    let target = uri.path_and_query().unwrap().as_str().to_string();
    let (phase, wall, held, session) = {
        let mut s = site.lock().unwrap();
        s.requests.push(json!({
            "method": "GET", "uri": target, "cookie": header(&headers, "cookie"),
        }));
        let session = cookie_value(&headers, "bb_data").filter(|v| s.sessions.contains(v.as_str()));
        (s.phase, s.wall, s.held.take(), session)
    };
    if let Some((held, release)) = held {
        held.notify_one();
        release.notified().await;
    }
    let q = parse_query(uri.query().unwrap_or(""));
    let f = q.get("f").to_string();
    let page = q.get("start").parse::<i64>().unwrap_or(0) / 50;
    let Some(_) = session else {
        return redirect(&format!("/login.php?redirect=viewforum.php%3Ff%3D{f}"));
    };
    if wall && f == "144" {
        return html(StatusCode::OK, LOGIN_FORM);
    }
    let status = match f.as_str() {
        "303" => return html(StatusCode::OK, "\n  \n"),
        "288" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::OK,
    };
    let body = (phase == "changed" || phase == "broken")
        .then(|| fixture(&format!("{phase}_{f}_{page}.html")))
        .flatten()
        .or_else(|| fixture(&format!("forum_{f}_{page}.html")))
        .unwrap_or_else(|| EMPTY_LISTING.as_bytes().to_vec());
    html(status, without_downloads(body))
}

async fn serve_site(site: Shared) -> String {
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(site.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(host: &str, user: &str, password: &str) -> ulov_config::Config {
    let mut cfg = ulov_config::Config::defaults();
    let ts = &mut cfg.trackers.korsars;
    ts.host = host.into();
    ts.login.u = user.into();
    ts.login.p = password.into();
    ts.parse_delay = 0;
    ts.log = true;
    cfg.log_parsers = true;
    cfg
}

fn setup(cfg: ulov_config::Config, db: &Arc<Db>, data: &Path) -> (Arc<Cron>, Arc<Fetcher>) {
    let fetcher = Fetcher::new(cfg.clone(), data, Arc::new(NoFlare));
    let cron = Cron::new(cfg, db.clone(), fetcher.clone(), data);
    (cron, fetcher)
}

/// Ответ маршрута: код и тело.
async fn reply(cron: &Cron, op: &str, query: &str) -> Value {
    let r = cron.run("korsars", op, &parse_query(query)).await.unwrap();
    let mut body = r.body;
    body["code"] = json!(r.status);
    body
}

/// `sortedLines` генератора.
fn sorted_lines(text: &str) -> String {
    if text == "ok" || text == "work" {
        return text.into();
    }
    let mut lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
    lines.sort_unstable();
    lines.join("\n") + "\n"
}

/// Запрос как `json.Marshal` карты: ключи по алфавиту, `&`, `<`, `>`
/// экранированы. По этой строке генератор сортирует запросы.
fn go_marshal(v: &Value) -> String {
    let obj = v.as_object().unwrap();
    let sorted: BTreeMap<&String, &Value> = obj.iter().collect();
    serde_json::to_string(&sorted)
        .unwrap()
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}

fn mask_time(v: &str, start: GoTime) -> Value {
    match gotime::parse_rfc3339_strict(v) {
        Some(t) if t >= start => json!("<now>"),
        _ => json!(v),
    }
}

/// Бакеты и индекс, как `anilibertyDump` генератора.
fn dump(db: &Arc<Db>, start: GoTime) -> (Value, Value) {
    db.save_changes_to_file_now().unwrap();
    let mut buckets = serde_json::Map::new();
    let mut index = serde_json::Map::new();
    for (key, info) in db.master_entries() {
        let when = gotime::format_rfc3339_nano(info.update_time);
        index.insert(key.clone(), mask_time(&when, start));
        let b = db.open_read_no_cache(&key).unwrap();
        let mut rows: serde_json::Map<String, Value> =
            serde_json::from_value(serde_json::to_value(&b).unwrap()).unwrap();
        for row in rows.values_mut() {
            for k in ["createTime", "updateTime"] {
                if let Some(v) = row.get(k).and_then(Value::as_str).map(str::to_string) {
                    row[k] = mask_time(&v, start);
                }
            }
            for k in ["voices", "languages"] {
                if let Some(arr) = row.get_mut(k).and_then(Value::as_array_mut) {
                    arr.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                }
            }
            if let Some(arr) = row.get_mut("seasons").and_then(Value::as_array_mut) {
                arr.sort_by_key(Value::as_i64);
            }
        }
        buckets.insert(key, Value::Object(rows));
    }
    (Value::Object(buckets), Value::Object(index))
}

/// Файл задач: сегодняшняя полночь по Москве — `<today>`, номер цикла —
/// `<cycle>` (`korsarsTasks`).
fn tasks(work: &Path) -> Value {
    let Ok(raw) = std::fs::read_to_string(work.join("temp/korsars_taskParse.json")) else {
        return json!("missing");
    };
    let msk = jiff::tz::TimeZone::get("Europe/Moscow").unwrap();
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(msk)
        .start_of_day()
        .unwrap()
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string();
    let mut v: Value = serde_json::from_str(&raw.replace(&today, "<today>")).unwrap();
    for list in v.as_object_mut().unwrap().values_mut() {
        for t in list.as_array_mut().unwrap() {
            if t.get("parseAllCycleId").is_some() {
                t["parseAllCycleId"] = json!("<cycle>");
            }
        }
    }
    v
}

/// Файл сессии домена 127.0.0.1 без времени (`korsarsSession`).
fn session(dir: &Path) -> Value {
    let Ok(raw) = std::fs::read(dir.join("127.0.0.1.json")) else {
        return json!("missing");
    };
    let mut v: Value = serde_json::from_slice(&raw).unwrap();
    if v.get("auth_saved_at").is_some() {
        v["auth_saved_at"] = json!("<time>");
    }
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn matches_go_parser() {
    let want = golden();
    let site: Shared = Arc::new(Mutex::new(Site {
        phase: "normal",
        ..Site::default()
    }));
    let host = serve_site(site.clone()).await;
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    // Задачи прошлого запуска: страница за пейджером 282 и страница раздела,
    // корень которого отвечает пустым телом.
    std::fs::create_dir_all(work.join("temp")).unwrap();
    std::fs::write(
        work.join("temp/korsars_taskParse.json"),
        r#"{"282":[{"updateTime":"0001-01-01T00:00:00","page":7}],"303":[{"updateTime":"0001-01-01T00:00:00","page":3}]}"#,
    )
    .unwrap();
    let cfg = config(&host, "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), &work));
    let start = GoTime::now();

    let mut got = serde_json::Map::new();
    let mut requests = serde_json::Map::new();
    let take = |sorted: bool| {
        let mut reqs = std::mem::take(&mut site.lock().unwrap().requests);
        if sorted {
            reqs.sort_by_cached_key(go_marshal);
        }
        if reqs.is_empty() {
            Value::Null
        } else {
            Value::Array(reqs)
        }
    };

    // Вход не настроен; пароль отвергнут, затем пауза входа.
    let (c, _) = setup(config(&host, " ", "x"), &db, &work);
    got.insert("unconfigured".into(), reply(&c, "parse", "").await);
    // parsealltask и parselatest входят до обхода: запросов нет, хотя задачи
    // на диске есть.
    got.insert(
        "unconfigured_all".into(),
        reply(&c, "parsealltask", "").await,
    );
    got.insert(
        "unconfigured_latest".into(),
        reply(&c, "parselatest", "pages=5").await,
    );
    requests.insert("unconfigured".into(), take(false));
    let (refused, _) = setup(config(&host, "stub-user", "wrong"), &db, &work);
    got.insert("refused".into(), reply(&refused, "parse", "").await);
    got.insert("held_off".into(), reply(&refused, "parse", "").await);
    requests.insert("refused".into(), take(false));

    let (cron, fetcher) = setup(cfg.clone(), &db, &work);
    for op in ["parse", "updatetasksparse", "parsealltask", "parselatest"] {
        assert!(cron.has_route("korsars", op), "{op}");
    }
    for (name, query) in [
        ("first", ""),
        ("second", ""),
        ("page1", "page=1"),
        // page·50 переполняется, как int у Go: start=-50.
        ("bigpage", "page=9223372036854775807"),
        ("negpage", "page=-1"),
    ] {
        got.insert(name.into(), reply(&cron, "parse", query).await);
        requests.insert(name.into(), take(false));
    }

    let r = cron
        .run("korsars", "updatetasksparse", &parse_query(""))
        .await
        .unwrap();
    assert_eq!(r.status, 200);
    got.insert("updatetasksparse".into(), json!(r.raw.unwrap()));
    requests.insert("updatetasksparse".into(), take(false));
    let mut latest = reply(&cron, "parselatest", "pages=2").await;
    latest["text"] = json!(sorted_lines(latest["text"].as_str().unwrap()));
    got.insert("parselatest".into(), latest);
    requests.insert("parselatest".into(), take(true));
    for i in 1..=4 {
        let name = format!("parsealltask{i}");
        got.insert(name.clone(), reply(&cron, "parsealltask", "").await);
        requests.insert(name, take(true));
    }
    got.insert(
        "parsealltask_force".into(),
        reply(&cron, "parsealltask", "force=true").await,
    );
    requests.insert("parsealltask_force".into(), take(true));
    let mut latest0 = reply(&cron, "parselatest", "pages=0").await;
    latest0["text"] = json!(sorted_lines(latest0["text"].as_str().unwrap()));
    got.insert("parselatest0".into(), latest0);
    requests.insert("parselatest0".into(), take(true));
    got.insert("tasks".into(), tasks(&work));

    // Задач нет (свой каталог данных): parsealltask и parselatest сначала
    // строят их. Сессия — из общего хранилища.
    fetcher.sessions().flush();
    for (name, op, query) in [
        ("fresh_all", "parsealltask", ""),
        ("fresh_latest", "parselatest", "pages=1"),
    ] {
        let dir = work.join(name);
        let f = Fetcher::new(cfg.clone(), &work, Arc::new(NoFlare));
        let fresh = Cron::new(cfg.clone(), db.clone(), f, &dir);
        let mut r = reply(&fresh, op, query).await;
        r["text"] = json!(sorted_lines(r["text"].as_str().unwrap()));
        got.insert(name.into(), r);
        requests.insert(name.into(), take(true));
        got.insert(format!("{name}_tasks"), tasks(&dir));
    }

    // Задачи на диске не по порядку: parselatest берёт страницы с меньшими
    // номерами.
    let unordered = work.join("unordered");
    std::fs::create_dir_all(unordered.join("temp")).unwrap();
    std::fs::write(
        unordered.join("temp/korsars_taskParse.json"),
        r#"{"282":[{"updateTime":"0001-01-01T00:00:00","page":1},{"updateTime":"0001-01-01T00:00:00","page":0}]}"#,
    )
    .unwrap();
    let f = Fetcher::new(cfg.clone(), &work, Arc::new(NoFlare));
    let u = Cron::new(cfg.clone(), db.clone(), f, &unordered);
    got.insert(
        "unordered_latest".into(),
        reply(&u, "parselatest", "pages=1").await,
    );
    requests.insert("unordered_latest".into(), take(false));
    got.insert("unordered_tasks".into(), tasks(&unordered));

    // Ни одной страницы с раздачами — «ok»; pages по умолчанию (5) — у
    // обработчика.
    let empty = work.join("empty");
    std::fs::create_dir_all(empty.join("temp")).unwrap();
    std::fs::write(
        empty.join("temp/korsars_taskParse.json"),
        r#"{"121":[{"updateTime":"0001-01-01T00:00:00","page":0},{"updateTime":"0001-01-01T00:00:00","page":1}]}"#,
    )
    .unwrap();
    let f = Fetcher::new(cfg.clone(), &work, Arc::new(NoFlare));
    let e = Cron::new(cfg.clone(), db.clone(), f, &empty);
    got.insert("empty_latest".into(), reply(&e, "parselatest", "").await);
    requests.insert("empty_latest".into(), take(false));

    site.lock().unwrap().phase = "changed";
    got.insert("changed".into(), reply(&cron, "parse", "").await);
    requests.insert("changed".into(), take(false));

    // Бакет «Сломанный / Broken» не читается (на его месте каталог): записи
    // страницы 46 не пишутся, остальные разделы — да.
    std::fs::create_dir_all(db.path_db(&name_to_hash("Сломанный", "Broken"))).unwrap();
    site.lock().unwrap().phase = "broken";
    got.insert("broken".into(), reply(&cron, "parse", "").await);
    requests.insert("broken".into(), take(false));
    // В parsealltask ошибка записи бюджет страницы не тратит.
    got.insert(
        "broken_all".into(),
        reply(&cron, "parsealltask", "force=true").await,
    );
    requests.insert("broken_all".into(), take(true));
    got.insert("broken_tasks".into(), tasks(&work));
    site.lock().unwrap().phase = "normal";

    // Хост записей сменился (с путём /kr), список — через alias. Сессия — с
    // диска, вход не нужен.
    fetcher.sessions().flush();
    let mut moved = config(&format!("{host}/kr"), "stub-user", "stub pass&=");
    moved.trackers.korsars.alias = format!(" {host} ");
    let (m, _) = setup(moved, &db, &work);
    got.insert("moved".into(), reply(&m, "parse", "").await);
    requests.insert("moved".into(), take(false));

    // Сайт забыл сессии: страница — форма входа, вход, страница снова.
    site.lock().unwrap().sessions.clear();
    got.insert("expired".into(), reply(&cron, "parse", "").await);
    requests.insert("expired".into(), take(false));

    // Раздел 144 всегда отдаёт форму входа: parse пропускает раздел,
    // parselatest останавливается.
    site.lock().unwrap().wall = true;
    got.insert("wall".into(), reply(&cron, "parse", "").await);
    requests.insert("wall".into(), take(false));
    let mut wall_latest = reply(&cron, "parselatest", "pages=1").await;
    assert_eq!(wall_latest["code"], 500);
    wall_latest.as_object_mut().unwrap().remove("text");
    got.insert("wall_latest".into(), wall_latest);
    got.insert(
        "wall_all".into(),
        reply(&cron, "parsealltask", "force=true").await,
    );
    take(false);
    site.lock().unwrap().wall = false;

    // Лишний тип у записи 4302, бакет которой пишется из-за соседней на той
    // же странице (у 4303 другие сиды): заменяется на месте.
    let edit = |url: &str, field: &str, value: Value| {
        let key = name_to_hash("Фильм два", "Film Two");
        let mut b = db.open_read(&key).unwrap();
        let url = format!("{host}{url}");
        let mut row = b[&url].as_deref().unwrap().clone();
        row.insert(field.into(), value);
        b.insert(url, Some(row.into()));
        db.save_bucket(&key, b, GoTime::now());
    };
    edit(
        "/viewtopic.php?t=4302",
        "types",
        json!(["movie", "multfilm", "multserial"]),
    );
    edit("/viewtopic.php?t=4303", "sid", json!(99));

    // Второй прогон, пока первый ждёт ответа: parse и parsealltask — «work».
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    site.lock().unwrap().held = Some((held.clone(), release.clone()));
    let first = {
        let cron = cron.clone();
        tokio::spawn(async move { reply(&cron, "parse", "").await })
    };
    held.notified().await;
    got.insert("busy".into(), reply(&cron, "parse", "").await);
    got.insert("busy_all".into(), reply(&cron, "parsealltask", "").await);
    release.notify_one();
    got.insert("held".into(), first.await.unwrap());
    take(false);

    let mut disabled = config(&host, "stub-user", "stub pass&=");
    disabled.disable_trackers = vec!["rutor".into(), " KORSARS ".into()];
    got.insert(
        "disabled".into(),
        reply(&setup(disabled, &db, &work).0, "parse", "").await,
    );
    got.insert(
        "conf".into(),
        reply(
            &setup(config("", "stub-user", "stub pass&="), &db, &work).0,
            "parse",
            "",
        )
        .await,
    );
    // Отказ соединения: сессия домена 127.0.0.1 — из хранилища, вход не
    // нужен, а каждый раздел — ошибка запроса и пропускается.
    fetcher.sessions().flush();
    let down_cfg = config("http://127.0.0.1:1", "stub-user", "stub pass&=");
    let f = Fetcher::new(down_cfg.clone(), &work, Arc::new(NoFlare));
    let down = Cron::new(down_cfg, db.clone(), f, work.join("down"));
    got.insert("down".into(), reply(&down, "parse", "").await);
    // updatetasksparse пропускает разделы, корень которых не скачался.
    let r = down
        .run("korsars", "updatetasksparse", &parse_query(""))
        .await
        .unwrap();
    got.insert("down_tasks".into(), json!(r.raw.unwrap()));
    requests.insert("tail".into(), take(false));

    fetcher.sessions().flush();
    got.insert("session".into(), session(&work.join("cookie")));

    // Сохранённая сессия старше суток не берётся: вход (по хосту записей с
    // путём /kr) и новая сессия. Значение — живая на сайте сессия d2.
    let stale = work.join("stale");
    std::fs::create_dir_all(stale.join("cookie")).unwrap();
    let old = GoTime::now().unix_nanos() / 1_000_000_000 - 25 * 3600;
    std::fs::write(
        stale.join("cookie/127.0.0.1.json"),
        format!(
            r#"{{"domain":"127.0.0.1","auth_cookie":"bb_data=d2; bb_t=t","auth_saved_at":{old}}}"#
        ),
    )
    .unwrap();
    let mut stale_cfg = config(&format!("{host}/kr"), "stub-user", "stub pass&=");
    stale_cfg.trackers.korsars.alias = host.clone();
    // Кука из конфига на вход не уходит.
    stale_cfg.trackers.korsars.cookie = "cfg=1".into();
    let (s, f) = setup(stale_cfg, &db, &stale);
    got.insert("stale".into(), reply(&s, "parse", "").await);
    requests.insert("stale".into(), take(false));
    f.sessions().flush();
    got.insert("stale_session".into(), session(&stale.join("cookie")));

    // Сессия, свежая по нашим часам и мёртвая на сайте (каждая — в своём
    // хранилище): refused — вход отвергнут, файл сессии удаляется, разделы
    // пропускаются; empty — после нового входа раздел 303 отдаёт пробелы, и
    // parselatest останавливается с work_login.
    for name in ["relogin_refused", "relogin_empty"] {
        let dir = work.join(name);
        std::fs::create_dir_all(dir.join("cookie")).unwrap();
        std::fs::create_dir_all(dir.join("temp")).unwrap();
        let now = GoTime::now().unix_nanos() / 1_000_000_000;
        std::fs::write(
            dir.join("cookie/127.0.0.1.json"),
            format!(
                r#"{{"domain":"127.0.0.1","auth_cookie":"bb_data=dead; bb_t=t","auth_saved_at":{now}}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("temp/korsars_taskParse.json"),
            r#"{"303":[{"updateTime":"0001-01-01T00:00:00","page":0}]}"#,
        )
        .unwrap();
        let r = if name == "relogin_refused" {
            let (c, f) = setup(config(&host, "stub-user", "wrong"), &db, &dir);
            let r = reply(&c, "parse", "").await;
            f.sessions().flush();
            r
        } else {
            let (c, f) = setup(cfg.clone(), &db, &dir);
            let r = reply(&c, "parselatest", "pages=1").await;
            f.sessions().flush();
            r
        };
        got.insert(name.into(), r);
        requests.insert(name.into(), take(false));
        got.insert(format!("{name}_session"), session(&dir.join("cookie")));
    }
    let log = std::fs::read_to_string(work.join("log/korsars.log")).unwrap();
    let mut lines: Vec<String> = log
        .trim()
        .split('\n')
        .map(|l| l.split_once(" | ").map_or(l, |(_, rest)| rest).to_string())
        .collect();
    lines.sort();
    got.insert("requests".into(), Value::Object(requests));
    got.insert("log".into(), json!(lines));
    let (buckets, index) = dump(&db, start);
    got.insert("buckets".into(), buckets);
    got.insert("index".into(), index);
    let got: Value =
        serde_json::from_str(&Value::Object(got).to_string().replace(&host, "http://HOST"))
            .unwrap();

    let (want, got) = (want.as_object().unwrap(), got.as_object().unwrap());
    let keys: std::collections::BTreeSet<&String> = want.keys().chain(got.keys()).collect();
    for key in keys {
        if key == "buckets" || key == "requests" {
            let (w, g) = (&want[key], &got[key]);
            let names: std::collections::BTreeSet<&String> = w
                .as_object()
                .unwrap()
                .keys()
                .chain(g.as_object().unwrap().keys())
                .collect();
            for b in names {
                assert_eq!(g.get(b), w.get(b), "{key} {b}");
            }
            continue;
        }
        assert_eq!(got.get(key), want.get(key), "{key}");
    }
}

/// Пауза `parseDelay` — перед каждой страницей `parselatest` и
/// `parsealltask` (и первой), у `parse` между разделами паузы нет.
#[tokio::test(flavor = "multi_thread")]
async fn delays_like_go() {
    async fn site(State(log): State<Arc<PauseLog>>, uri: Uri) -> Response {
        log.request(uri.to_string());
        html(StatusCode::OK, EMPTY_LISTING)
    }
    let log: Arc<PauseLog> = Arc::default();
    let app = axum::Router::new().fallback(site).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::create_dir_all(dir.join("cookie")).unwrap();
    std::fs::create_dir_all(dir.join("temp")).unwrap();
    let now = GoTime::now().unix_nanos() / 1_000_000_000;
    std::fs::write(
        dir.join("cookie/127.0.0.1.json"),
        format!(r#"{{"domain":"127.0.0.1","auth_cookie":"bb_data=1","auth_saved_at":{now}}}"#),
    )
    .unwrap();
    std::fs::write(
        dir.join("temp/korsars_taskParse.json"),
        r#"{"282":[{"updateTime":"0001-01-01T00:00:00","page":0},{"updateTime":"0001-01-01T00:00:00","page":1}]}"#,
    )
    .unwrap();
    let mut cfg = config(&format!("http://{addr}"), "stub-user", "stub pass&=");
    cfg.trackers.korsars.parse_delay = 400;
    let db = Arc::new(Db::new(cfg.clone(), dir));
    let (cron, _) = setup(cfg, &db, dir);
    cron.ctx().record_pauses(log.clone());

    for (op, query) in [("parselatest", "pages=2"), ("parsealltask", "force=true")] {
        reply(&cron, op, query).await;
        assert_eq!(
            log.take(),
            [
                "pause 400",
                "/viewforum.php?f=282",
                "pause 400",
                "/viewforum.php?f=282&start=50",
            ],
            "{op}"
        );
    }
    reply(&cron, "parse", "").await;
    let lines = log.take();
    assert_eq!(lines.len(), 24);
    assert!(
        lines.iter().all(|l| l.starts_with("/viewforum.php?f=")),
        "{lines:?}"
    );
}

/// Строки живой разметки, которые Go теряет (осознанное отличие): `<wbr>` в
/// названии и даты «Сегодня» и «Вчера» — по Москве, как время на сайте.
#[tokio::test(flavor = "multi_thread")]
async fn rows_go_loses() {
    fn row(id: u32, title: &str, date: &str) -> String {
        format!(
            r#"<tr id="tr-{id}"><td><a id="tt-{id}" href="./viewtopic.php?t={id}" class="torTopic tt-text"><b>{title}</b></a></td>
<td><span class="seedmed" title="Seeders"><b>13</b></span><span class="leechmed" title="Leechers"><b>4</b></span>
<a href="./dl.php?id={id}" class="small">5.06&nbsp;GB</a> <a href="magnet:?xt=urn:btih:{id:040}">m</a></td>
<td class="tCenter small nowrap"><p>{date}</p></td></tr>
"#
        )
    }
    async fn site(uri: Uri) -> Response {
        if uri.query() != Some("f=31") {
            return html(StatusCode::OK, EMPTY_LISTING);
        }
        let rows = [
            row(
                1,
                "Плетёный муж / Wicker (2026) WEB-DLRip-AV<wbr>C | D",
                "Сегодня, в 00:00",
            ),
            row(2, "Квант / Quantum (2008) WEB-DLRip", "Вчера, в 20:01"),
            row(3, "Курсив / <i>Italic</i> (2020)", "2026-12-19 16:02"),
        ];
        html(
            StatusCode::OK,
            format!(
                r#"<html><body><a href="login.php?logout=1">Выход</a><table>{}</table></body></html>"#,
                rows.concat()
            ),
        )
    }
    let app = axum::Router::new().fallback(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::create_dir_all(dir.join("cookie")).unwrap();
    let now = GoTime::now().unix_nanos() / 1_000_000_000;
    std::fs::write(
        dir.join("cookie/127.0.0.1.json"),
        format!(r#"{{"domain":"127.0.0.1","auth_cookie":"bb_data=1","auth_saved_at":{now}}}"#),
    )
    .unwrap();
    let cfg = config(&format!("http://{addr}"), "stub-user", "stub pass&=");
    let db = Arc::new(Db::new(cfg.clone(), dir));
    let (cron, _) = setup(cfg, &db, dir);
    let start = GoTime::now();
    let msk = jiff::tz::TimeZone::get("Europe/Moscow").unwrap();
    let today = jiff::Timestamp::now().to_zoned_datetime(msk.clone()).date();
    let got = reply(&cron, "parse", "").await;
    assert_eq!(
        (got["code"].clone(), got["added"].clone()),
        (json!(200), json!(2)),
        "{got}"
    );

    let utc = |d: jiff::civil::Date, h, m| {
        d.at(h, m, 0, 0)
            .to_zoned_datetime(msk.clone())
            .unwrap()
            .timestamp()
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let (buckets, _) = dump(&db, start);
    let mut rows: Vec<(String, String)> = buckets
        .as_object()
        .unwrap()
        .values()
        .flat_map(|b| b.as_object().unwrap().values())
        .map(|r| {
            (
                r["title"].as_str().unwrap().to_string(),
                r["createTime"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            (
                "Квант / Quantum (2008) WEB-DLRip".to_string(),
                utc(today.yesterday().unwrap(), 20, 1)
            ),
            (
                "Плетёный муж / Wicker (2026) WEB-DLRip-AVC | D".to_string(),
                utc(today, 0, 0)
            ),
        ]
    );
}

/// Сайт для учётной записи без VIP: вместо magnet в строке отказ, `.torrent`
/// отдаёт `dl.php`.
#[derive(Default)]
struct NoVip {
    /// Строки раздела 31, страница 0.
    rows: String,
    /// Ответы `dl.php` по номеру: код и тело.
    files: BTreeMap<u32, (u16, Vec<u8>)>,
    /// Живая сессия `dl.php`; с чужой — форма входа.
    session: String,
    /// Какую сессию выдаёт вход.
    issue: String,
    log: Vec<String>,
}

const REFUSED: &str = r#"<a href="viewtopic.php?t=31555" title="У Вас отключен VIP статус. Скачивание по MAGNET-URI недоступно!">O_o?</a>"#;

fn no_vip_row(id: u32, title: &str, size: &str, seeds: u32, magnet: &str) -> String {
    format!(
        r#"<tr id="tr-{id}"><td><a id="tt-{id}" href="./viewtopic.php?t={id}" class="torTopic tt-text"><b>{title}</b></a></td>
<td><span class="seedmed" title="Seeders"><b>{seeds}</b></span><span class="leechmed" title="Leechers"><b>1</b></span>
<a href="./dl.php?id={}" class="small">{size}&nbsp;GB</a> <b>{magnet}</b></td><td><p>2026-12-19 16:02</p></td></tr>
"#,
        id + 1000
    )
}

fn torrent(name: &str) -> (u16, Vec<u8>) {
    let s = |v: &str| format!("{}:{v}", v.len());
    let own = "http://korsars.pro/bt/announce.php?uk=OWNKEY123456";
    let body = format!(
        "d{}{}{}ll{}el{}ee{}d{}i1e{}{}ee",
        s("announce"),
        s(own),
        s("announce-list"),
        s("udp://opentor.net:6969"),
        s(own),
        s("info"),
        s("length"),
        s("name"),
        s(name)
    );
    (200, body.into_bytes())
}

async fn no_vip_site(
    State(site): State<Arc<Mutex<NoVip>>>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let mut s = site.lock().unwrap();
    let mine = cookie_value(&headers, "bb_data").unwrap_or_default();
    let query = parse_query(uri.query().unwrap_or(""));
    match uri.path() {
        "/login.php" => {
            s.log.push("login".into());
            let cookie = format!("bb_data={}", s.issue);
            (
                StatusCode::FOUND,
                [("location", "/"), ("set-cookie", &cookie)],
            )
                .into_response()
        }
        "/dl.php" => {
            s.log.push(format!("{} {mine}", query.get("id")));
            if mine != s.session {
                return html(StatusCode::OK, LOGIN_FORM);
            }
            match s.files.get(&query.get("id").parse().unwrap()) {
                // Сеть отказала.
                Some((0, _)) => redirect("http://127.0.0.1:1/"),
                Some((code, body)) => html(StatusCode::from_u16(*code).unwrap(), body.clone()),
                None => html(StatusCode::OK, "<html>Файл не найден</html>"),
            }
        }
        _ if query.get("f") == "31" && query.get("start").is_empty() => html(
            StatusCode::OK,
            format!("<html><table>{}</table></html>", s.rows),
        ),
        _ => html(StatusCode::OK, EMPTY_LISTING),
    }
}

struct NoVipEnv {
    site: Arc<Mutex<NoVip>>,
    cron: Arc<Cron>,
    db: Arc<Db>,
    host: String,
    dir: tempfile::TempDir,
}

impl NoVipEnv {
    async fn new() -> NoVipEnv {
        let site = Arc::new(Mutex::new(NoVip {
            session: "one".into(),
            issue: "two".into(),
            ..NoVip::default()
        }));
        let app = axum::Router::new()
            .fallback(no_vip_site)
            .with_state(site.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cookie")).unwrap();
        std::fs::create_dir_all(dir.path().join("temp")).unwrap();
        let now = GoTime::now().unix_nanos() / 1_000_000_000;
        std::fs::write(
            dir.path().join("cookie/127.0.0.1.json"),
            format!(
                r#"{{"domain":"127.0.0.1","auth_cookie":"bb_data=one","auth_saved_at":{now}}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("temp/korsars_taskParse.json"),
            r#"{"31":[{"updateTime":"0001-01-01T00:00:00","page":0}]}"#,
        )
        .unwrap();
        let cfg = config(&host, "stub-user", "stub pass&=");
        let db = Arc::new(Db::new(cfg.clone(), dir.path()));
        let (cron, _) = setup(cfg, &db, dir.path());
        cron.ctx().skip_fixed_pauses();
        NoVipEnv {
            site,
            cron,
            db,
            host,
            dir,
        }
    }

    fn site(&self) -> std::sync::MutexGuard<'_, NoVip> {
        self.site.lock().unwrap()
    }

    /// Итог `parse` и запросы к `dl.php` и входу.
    async fn parse(&self) -> (String, Vec<String>) {
        let r = reply(&self.cron, "parse", "").await;
        let what = match r["code"].as_i64() {
            Some(200) => r["text"].as_str().unwrap().to_string(),
            code => format!("{code:?} {} {}", r["status"], r["error"]),
        };
        (what, std::mem::take(&mut self.site().log))
    }

    fn record(&self, id: u32) -> ulov_filedb::Torrent {
        let b = self.db.open_read(&name_to_hash("Фильм", "Film")).unwrap();
        let url = format!("{}/viewtopic.php?t={id}", self.host);
        b[&url].as_deref().unwrap().clone()
    }

    fn magnet(&self, id: u32) -> String {
        self.record(id)["magnet"].as_str().unwrap().to_string()
    }
}

fn log(lines: &[&str]) -> Vec<String> {
    lines.iter().map(ToString::to_string).collect()
}

/// Без VIP magnet берётся из `.torrent`, а файл качается, только когда нужен.
/// Личный ключ не попадает в базу и уходит из прежних записей.
#[tokio::test(flavor = "multi_thread")]
async fn torrents_without_vip() {
    let env = NoVipEnv::new().await;
    let own = r#"<a href="magnet:?xt=urn:btih:aa&amp;tr=http%3A%2F%2Fkorsars.pro%2Fbt%2Fannounce.php%3Fuk%3DOWNKEY123456">m</a>"#;
    let rows = |title: &str, size: &str, seeds: u32| {
        [
            no_vip_row(1, title, size, seeds, REFUSED),
            no_vip_row(2, "Фильм / Film (2002)", "2", 5, REFUSED),
            no_vip_row(3, "Фильм / Film (2003)", "3", 5, REFUSED),
            no_vip_row(4, "Фильм / Film (2004)", "4", 5, REFUSED),
            // У VIP magnet есть, и файл не нужен.
            no_vip_row(5, "Фильм / Film (2005)", "5", 5, own),
        ]
        .concat()
    };
    env.site().rows = rows("Фильм / Film (2001)", "1", 5);
    env.site().files = BTreeMap::from([
        (1001, torrent("one")),
        (1003, (0, Vec::new())),
        (1004, (404, b"<html>".to_vec())),
    ]);
    let (r, asked) = env.parse().await;
    assert_eq!(r, "fetched=5 +2 ~0 =0 dup=0 failed=3");
    assert_eq!(
        asked,
        log(&["1001 one", "1002 one", "1003 one", "1004 one"])
    );
    let first = env.magnet(1);
    assert!(first.starts_with("magnet:?xt=urn:btih:"), "{first}");
    assert!(
        first.ends_with("&dn=one&tr=udp%3A%2F%2Fopentor.net%3A6969"),
        "{first}"
    );
    assert_eq!(env.magnet(5), "magnet:?xt=urn:btih:aa");
    assert_eq!(env.record(1)["sizeName"], "1\u{a0}GB");

    // Сиды обновляются без файла, неудачные строки спрашиваются снова.
    env.site().rows = rows("Фильм / Film (2001)", "1", 7);
    env.site().files.insert(1002, torrent("two"));
    env.site().files.insert(1003, torrent("three"));
    let (r, asked) = env.parse().await;
    assert_eq!(r, "fetched=5 +2 ~1 =1 dup=0 failed=1");
    assert_eq!(asked, log(&["1002 one", "1003 one", "1004 one"]));
    assert_eq!(env.record(1)["sid"], 7);
    env.site().files.insert(1004, torrent("four"));
    assert_eq!(env.parse().await.1, log(&["1004 one"]));

    // Новое название или размер — файл сменился.
    for (title, size, name) in [
        ("Фильм / Film (2001) 1080p", "1", "retitled"),
        ("Фильм / Film (2001) 1080p", "1.5", "resized"),
    ] {
        env.site().rows = rows(title, size, 7);
        env.site().files.insert(1001, torrent(name));
        let (r, asked) = env.parse().await;
        assert_eq!(r, "fetched=5 +0 ~1 =4 dup=0 failed=0", "{name}");
        assert_eq!(asked, log(&["1001 one"]), "{name}");
        assert!(env.magnet(1).contains(&format!("&dn={name}&")));
        assert_eq!(env.parse().await.1, log(&[]), "{name} again");
    }

    // Magnet, записанный раньше с ключом, чистится без запроса; пропавший
    // качается снова.
    let edit = |id: u32, magnet: &str| {
        let key = name_to_hash("Фильм", "Film");
        let mut b = env.db.open_read(&key).unwrap();
        let url = format!("{}/viewtopic.php?t={id}", env.host);
        let row = b.get_mut(&url).unwrap().as_mut().unwrap();
        Arc::make_mut(row).insert("magnet".into(), json!(magnet));
        env.db.save_bucket(&key, b, GoTime::now());
    };
    edit(
        2,
        "magnet:?xt=urn:btih:bb&tr=http%3A%2F%2Fkorsars.pro%2Fbt%2Fannounce.php%3Fuk%3DOWNKEY123456",
    );
    edit(3, " ");
    let (r, asked) = env.parse().await;
    assert_eq!(r, "fetched=5 +0 ~2 =3 dup=0 failed=0");
    assert_eq!(asked, log(&["1003 one"]));
    assert_eq!(env.magnet(2), "magnet:?xt=urn:btih:bb");
    assert!(env.magnet(3).contains("&dn=three&"));
    env.db.save_changes_to_file_now().unwrap();
    let (buckets, _) = dump(&env.db, GoTime::now());
    assert!(!buckets.to_string().contains("OWNKEY"));
}

/// Сессия умерла между страницей и файлом: вход и тот же файл снова.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_logs_in_again() {
    let env = NoVipEnv::new().await;
    env.site().rows = no_vip_row(1, "Фильм / Film (2001)", "1", 5, REFUSED);
    env.site().files.insert(1001, torrent("one"));
    env.site().session = "two".into();
    let (r, asked) = env.parse().await;
    assert_eq!(r, "fetched=1 +1 ~0 =0 dup=0 failed=0");
    assert_eq!(asked, log(&["1001 one", "login", "1001 two"]));
}

/// Вход есть, а `dl.php` всё равно отдаёт форму: обход останавливается,
/// записанное до отказа остаётся, страница цикла не закрывается.
#[tokio::test(flavor = "multi_thread")]
async fn closed_downloads_stop_every_crawl() {
    let env = NoVipEnv::new().await;
    let vip = r#"<a href="magnet:?xt=urn:btih:aa">m</a>"#;
    env.site().rows = [
        no_vip_row(1, "Фильм / Film (2001)", "1", 5, vip),
        no_vip_row(2, "Фильм / Film (2002)", "1", 5, REFUSED),
        no_vip_row(3, "Фильм / Film (2003)", "1", 5, REFUSED),
    ]
    .concat();
    env.site().session = "nobody".into();
    let want = "korsars: dl.php still served the login form after a fresh login: not authorized";
    let (r, asked) = env.parse().await;
    assert_eq!(r, format!("Some(500) \"work_login\" \"{want}\""));
    assert_eq!(asked, log(&["1002 one", "login", "1002 two"]));
    assert_eq!(env.magnet(1), "magnet:?xt=urn:btih:aa");
    for (op, query) in [("parselatest", "pages=1"), ("parsealltask", "")] {
        let r = reply(&env.cron, op, query).await;
        assert_eq!(
            (&r["code"], &r["status"], &r["error"]),
            (&json!(500), &json!("work_login"), &json!(want)),
            "{op}"
        );
        let page = &tasks(env.dir.path())["31"][0];
        assert_eq!(page["updateTime"], "0001-01-01T00:00:00", "{op}: {page}");
        assert!(page.get("parseAllAttempts").is_none(), "{op}: {page}");
    }
}

/// Двадцать отказов подряд — скачивание закрыто (например, лимит), и обход
/// останавливается; удача между ними начинает счёт заново.
#[tokio::test(flavor = "multi_thread")]
async fn many_refusals_stop_the_crawl() {
    let env = NoVipEnv::new().await;
    env.site().rows = (1..=41)
        .map(|id| {
            no_vip_row(
                id,
                &format!("Фильм / Film ({})", 1950 + id),
                "1",
                5,
                REFUSED,
            )
        })
        .collect();
    env.site().files.insert(1020, torrent("twenty"));
    let (r, asked) = env.parse().await;
    assert_eq!(
        r,
        "Some(500) \"work_login\" \"korsars: 20 .torrent downloads in a row were refused: not authorized\""
    );
    assert_eq!(asked.len(), 40);
    assert!(env.magnet(20).contains("&dn=twenty&"));
}

/// Перед каждым `.torrent` — 500 мс, у `parse` других пауз нет.
#[tokio::test(flavor = "multi_thread")]
async fn a_pause_before_every_download() {
    let env = NoVipEnv::new().await;
    env.site().rows = [1, 2]
        .map(|id| no_vip_row(id, &format!("Фильм / Film (200{id})"), "1", 5, REFUSED))
        .concat();
    let log: Arc<PauseLog> = Arc::default();
    let cron = Cron::new(
        (*env.cron.ctx().config()).clone(),
        env.db.clone(),
        env.cron.ctx().fetcher.clone(),
        env.dir.path(),
    );
    cron.ctx().record_pauses(log.clone());
    reply(&cron, "parse", "").await;
    assert_eq!(log.take(), ["pause 500", "pause 500"]);
}
