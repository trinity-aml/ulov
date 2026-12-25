//! То, чего не видит эталон `golden.rs`: файлы `wwwroot` с диска (у Go —
//! каталог рядом с процессом), пустой файл в `/stats/meta` и раздача, созданная
//! ровно в местную полночь.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::{HeaderMap, HeaderValue, Method};
use serde_json::json;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::tracks::TracksDb;
use ulov_filedb::{Bucket, Db};
use ulov_server::{Request, Response, Server, VersionInfo};

fn server(dir: &Path) -> Arc<Server> {
    std::fs::create_dir_all(dir.join("temp")).unwrap();
    let (cfg, _) = ulov_config::parse("");
    let db = Arc::new(Db::new(cfg.clone(), dir));
    let tracks = Arc::new(TracksDb::new(dir));
    let version = VersionInfo {
        version: "dev".into(),
        git_sha: "unknown".into(),
        git_branch: "unknown".into(),
        build_date: String::new(),
    };
    Server::new(cfg, db, tracks, version)
}

async fn get(
    s: &Arc<Server>,
    method: Method,
    url: &str,
    headers: &[(&'static str, &str)],
) -> Response {
    let mut h = HeaderMap::new();
    for (k, v) in headers {
        h.insert(*k, HeaderValue::from_str(v).unwrap());
    }
    let req = Request::from_target(method, url, h, Some("127.0.0.1".parse().unwrap())).unwrap();
    s.handle(req).await
}

fn header<'a>(r: &'a Response, name: &str) -> Option<&'a str> {
    r.header_value(name)
}

/// 2020-01-01T00:00:00.5Z: доля секунды проверяет запас `If-Modified-Since`.
fn mtime() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(1_577_836_800_500)
}

fn write_with_mtime(path: &Path, body: &[u8]) {
    std::fs::write(path, body).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime())
        .unwrap();
}

#[tokio::test]
async fn disk_files_override_embedded_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(&tmp.path().join("Data"));
    let www = tmp.path().join("wwwroot");
    std::fs::create_dir_all(www.join("img")).unwrap();
    write_with_mtime(&www.join("index.html"), b"<p>disk</p>");
    write_with_mtime(&www.join("a..b.html"), b"<p>dots</p>");
    write_with_mtime(&www.join("img/blob.xyz"), b"\x89PNG\r\n\x1a\n\0\0\0\0");
    s.set_wwwroot(&www);

    let r = get(&s, Method::GET, "/", &[]).await;
    assert_eq!(
        (r.status, r.body.as_slice()),
        (200, b"<p>disk</p>".as_slice())
    );
    let modified = "Wed, 01 Jan 2020 00:00:00 GMT";
    assert_eq!(header(&r, "Last-Modified"), Some(modified));
    assert_eq!(header(&r, "Content-Length"), Some("11"));

    // Время файла — 00:00:00.5, а дата в заголовке — до секунды: у Go запас
    // в секунду, и такой If-Modified-Since — 304.
    let r = get(&s, Method::GET, "/", &[("If-Modified-Since", modified)]).await;
    assert_eq!(r.status, 304);
    let r = get(
        &s,
        Method::GET,
        "/",
        &[("If-Modified-Since", "Tue, 31 Dec 2019 23:59:59 GMT")],
    )
    .await;
    assert_eq!(r.status, 200);
    // Свой If-Modified-Since — для любого метода; ServeContent смотрит его только
    // у GET и HEAD, так что запас виден на POST.
    let r = get(&s, Method::POST, "/", &[("If-Modified-Since", modified)]).await;
    assert_eq!(r.status, 304);

    // Имя с `..` readStatic не отдаёт, а у пути с расширением запасной страницы нет.
    let r = get(&s, Method::GET, "/a..b.html", &[]).await;
    assert_eq!(r.status, 404);

    // Неизвестное расширение — тип по байтам.
    let r = get(&s, Method::GET, "/img/blob.xyz", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "Content-Type"), Some("image/png"));
    assert_eq!(header(&r, "Cache-Control"), Some("public, max-age=300"));

    // Файла нет на диске — встроенный, со временем запуска.
    let r = get(&s, Method::GET, "/manifest.json", &[]).await;
    assert_eq!(r.status, 200);
    assert_ne!(header(&r, "Last-Modified"), Some(modified));
    assert!(r.body.starts_with(b"{"));
}

#[tokio::test]
async fn meta_omits_the_size_of_an_empty_file() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path());
    std::fs::write(tmp.path().join("temp/stats.json"), b"[]").unwrap();
    std::fs::write(tmp.path().join("temp/cf_auto.json"), b"").unwrap();
    let r = get(&s, Method::GET, "/stats/meta", &[]).await;
    assert_eq!(r.status, 200);
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    let files = v["files"].as_array().unwrap();
    assert_eq!(files[0]["name"], "stats.json");
    assert_eq!(files[0]["bytes"], 2);
    assert_eq!(files[2]["name"], "cf_auto.json");
    assert_eq!(files[2]["exists"], true);
    assert!(files[2].get("bytes").is_none(), "{}", files[2]);
    assert!(files[1].get("modifiedAt").is_none(), "{}", files[1]);
}

#[tokio::test]
async fn a_torrent_created_at_midnight_is_new_today() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path());
    let midnight = gotime::local_midnight_today();
    let before = GoTime::from_unix((midnight.unix_nanos() / 1_000_000_000) as i64 - 1, 0);
    let mut bucket = Bucket::new();
    for (url, created) in [
        ("http://edge.test/1", midnight),
        ("http://edge.test/2", before),
    ] {
        let t = json!({
            "trackerName": "edge",
            "url": url,
            "title": "Полночь / Midnight (2020)",
            "name": "Полночь",
            "originalname": "Midnight",
            "magnet": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "types": ["movie"],
            "createTime": gotime::format_rfc3339_utc(created),
            "updateTime": gotime::format_rfc3339_utc(created),
        });
        bucket.insert(url.into(), Some(t.as_object().unwrap().clone().into()));
    }
    s.db.save_bucket("полночь:midnight", bucket, midnight);
    ulov_server::stats::generate_stats_file(&s);
    let stats: serde_json::Value =
        serde_json::from_slice(&std::fs::read(tmp.path().join("temp/stats.json")).unwrap())
            .unwrap();
    assert_eq!(stats[0]["trackerName"], "edge");
    assert_eq!(stats[0]["alltorrents"], 2);
    assert_eq!(stats[0]["newtor"], 1);
    assert_eq!(stats[0]["update"], 1);
    assert_eq!(stats[0]["tracks"]["wait"], 2);

    let r = get(&s, Method::GET, "/stats/trackers/edge/new", &[]).await;
    let rows: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["url"], "http://edge.test/1");
}

/// Отбор самых новых идёт порциями, а итог — как у сортировки всего списка.
#[tokio::test]
async fn the_newest_of_many() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path());
    let start = 1_700_000_000;
    // Время идёт вразнобой, а у каждых двух записей оно одно.
    let seconds = |n: i64| (n * 1237 % 2600) / 2;
    for part in 0..4 {
        let mut bucket = Bucket::new();
        for n in (0..2600).filter(|n| n % 4 == part) {
            let url = format!("http://many.test/{n:04}");
            let at = gotime::format_rfc3339_utc(GoTime::from_unix(start + seconds(n), 0));
            let t = json!({"trackerName": "many", "url": url, "createTime": at, "updateTime": at});
            bucket.insert(url, Some(t.as_object().unwrap().clone().into()));
        }
        s.db.save_bucket(&format!("много{part}:many"), bucket, GoTime::now());
    }
    let mut want: Vec<i64> = (0..2600).collect();
    want.sort_by_key(|n| (-seconds(*n), *n));
    for limit in [1, 3, 600, 2599, 0] {
        let r = get(
            &s,
            Method::GET,
            &format!("/stats/trackers?limit={limit}"),
            &[],
        )
        .await;
        let rows: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        let got: Vec<&str> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["url"].as_str().unwrap())
            .collect();
        let take = if limit == 0 { 2600 } else { limit };
        let want: Vec<String> = want[..take]
            .iter()
            .map(|n| format!("http://many.test/{n:04}"))
            .collect();
        assert_eq!(got, want, "limit={limit}");
    }
}

#[tokio::test]
async fn a_stopping_server_drops_the_stats_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path());
    let t = json!({"trackerName": "edge", "url": "http://edge.test/1", "title": "А / B (2020)",
        "name": "А", "originalname": "B", "types": ["movie"]});
    let bucket = Bucket::from([(
        "http://edge.test/1".to_string(),
        Some(t.as_object().unwrap().clone().into()),
    )]);
    s.db.save_bucket("а:b", bucket, GoTime::now());
    let path = tmp.path().join("temp/stats.json");
    std::fs::write(&path, "прежний").unwrap();
    s.stop_background();
    get(&s, Method::GET, "/stats/refresh", &[]).await;
    s.wait_background().await;
    // Прежний файл цел: брошенный пересчёт ничего не пишет.
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "прежний");
}
