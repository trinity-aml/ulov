//! `Data/trackers.txt` против `RunTrackersCronOnce` Go (`tests/golden/trackerscron.json`,
//! генератор — `tools/server-golden`, `trackersgen`): те же бакеты, тот же
//! поддельный сайт трекеров. Сверяются файл, набор запросов к сайту (у Go их
//! больше: он проверяет адрес при каждом появлении) и прогон после остановки.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::Value;
use ulov_filedb::{Bucket, Db, GoTime, Torrent, name_to_hash};

#[derive(Deserialize)]
struct GoldenBucket {
    name: String,
    orig: String,
    #[serde(default)]
    broken: bool,
    rows: BTreeMap<String, serde_json::Map<String, Value>>,
}

#[derive(Deserialize)]
struct Golden {
    buckets: Vec<GoldenBucket>,
    #[serde(rename = "trackersTxt")]
    trackers_txt: String,
    requests: Vec<String>,
    err: String,
    #[serde(rename = "cancelledWrote")]
    cancelled_wrote: bool,
}

async fn tracker_site(seen: Arc<Mutex<BTreeSet<String>>>) -> String {
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let seen = seen.clone();
        async move {
            seen.lock()
                .unwrap()
                .insert(format!("{} {}", req.method(), req.uri()));
            match req.uri().path() {
                "/dead" => (StatusCode::NOT_FOUND, "gone\n").into_response(),
                "/redirect" => (StatusCode::FOUND, [(header::LOCATION, "/landed")]).into_response(),
                "/redirect-refused" => (
                    StatusCode::FOUND,
                    [(header::LOCATION, "http://127.0.0.1:1/x")],
                )
                    .into_response(),
                _ => "d8:intervali1800ee".into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr.to_string()
}

fn bucket_files(dir: &Path, out: &mut BTreeSet<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            bucket_files(&p, out);
        } else {
            out.insert(p);
        }
    }
}

/// `{HP}` в строке, в первом элементе массива и в поле `a` карты.
fn with_host(v: &Value, hp: &str) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("{HP}", hp)),
        Value::Array(a) => Value::Array(a.iter().map(|x| with_host(x, hp)).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), with_host(x, hp)))
                .collect(),
        ),
        v => v.clone(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trackers_txt_like_go() {
    let g: Golden = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/trackerscron.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let hp = tracker_site(seen.clone()).await;

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("Data");
    let (cfg, _) = ulov_config::parse("");
    let db = Arc::new(Db::new(cfg, &data));
    let mut broken = Vec::new();
    for b in &g.buckets {
        let rows: Bucket = b
            .rows
            .iter()
            .map(|(url, row)| {
                let t: Torrent = row
                    .iter()
                    .map(|(k, v)| (k.clone(), with_host(v, &hp)))
                    .collect();
                (url.clone(), Some(t.into()))
            })
            .collect();
        let mut before = BTreeSet::new();
        bucket_files(&data.join("fdb"), &mut before);
        db.save_bucket(&name_to_hash(&b.name, &b.orig), rows, GoTime::now());
        db.save_changes_to_file_now().unwrap();
        if b.broken {
            let mut after = BTreeSet::new();
            bucket_files(&data.join("fdb"), &mut after);
            broken.extend(after.difference(&before).cloned());
        }
    }
    assert!(!broken.is_empty());
    for f in &broken {
        std::fs::write(f, "not gzip").unwrap();
    }

    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let err = ulov_server::trackerscron::run_once(&db, &data, &stop)
        .await
        .err()
        .unwrap_or_default();
    assert_eq!(err, g.err);
    let txt = std::fs::read_to_string(data.join("trackers.txt")).unwrap();
    assert_eq!(txt.replace(&hp, "{HP}"), g.trackers_txt);
    let requests: Vec<String> = seen.lock().unwrap().iter().cloned().collect();
    assert_eq!(requests, g.requests);

    // Остановка: прогон кончается сразу и файл не пишет.
    std::fs::remove_file(data.join("trackers.txt")).unwrap();
    stop_tx.send(true).unwrap();
    ulov_server::trackerscron::run_once(&db, &data, &stop)
        .await
        .unwrap();
    assert_eq!(data.join("trackers.txt").exists(), g.cancelled_wrote);
}

/// Пустая база — пустой файл (прежний, длиннее, перезаписан), каталог создаётся.
#[tokio::test]
async fn an_empty_database_writes_an_empty_list() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("Data");
    let (cfg, _) = ulov_config::parse("");
    let db = Arc::new(Db::new(cfg, &data));
    let (_stop_tx, stop) = tokio::sync::watch::channel(false);
    ulov_server::trackerscron::run_once(&db, &data, &stop)
        .await
        .unwrap();
    assert_eq!(std::fs::read(data.join("trackers.txt")).unwrap(), b"");
    std::fs::write(data.join("trackers.txt"), "udp://old.example:80\n").unwrap();
    ulov_server::trackerscron::run_once(&db, &data, &stop)
        .await
        .unwrap();
    assert_eq!(std::fs::read(data.join("trackers.txt")).unwrap(), b"");
}

/// Каждый адрес проверяется один раз за прогон, удачный и неудачный (у Go —
/// при каждом появлении в magnet).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_address_is_checked_once() {
    let hits = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
    let app = axum::Router::new().fallback({
        let hits = hits.clone();
        move |req: axum::extract::Request| {
            let hits = hits.clone();
            async move {
                *hits
                    .lock()
                    .unwrap()
                    .entry(req.uri().to_string())
                    .or_default() += 1;
                if req.uri().path() == "/refused" {
                    return (
                        StatusCode::FOUND,
                        [(header::LOCATION, "http://127.0.0.1:1/")],
                    )
                        .into_response();
                }
                "ok".into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hp = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("Data");
    let (cfg, _) = ulov_config::parse("");
    let db = Arc::new(Db::new(cfg, &data));
    for (i, name) in ["Один", "Два"].iter().enumerate() {
        let magnet = format!(
            "magnet:?xt=urn:btih:{i}&tr=http%3A%2F%2F{hp}%2Fok&tr=http%3A%2F%2F{hp}%2Frefused"
        );
        let Value::Object(t) = serde_json::json!({"magnet": magnet}) else {
            unreachable!()
        };
        let rows: Bucket = [(format!("http://x.test/{i}"), Some(t.into()))]
            .into_iter()
            .collect();
        db.save_bucket(&name_to_hash(name, "x"), rows, GoTime::now());
    }
    let (_stop_tx, stop) = tokio::sync::watch::channel(false);
    ulov_server::trackerscron::run_once(&db, &data, &stop)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(data.join("trackers.txt")).unwrap(),
        format!("http://{hp}/ok")
    );
    assert_eq!(
        *hits.lock().unwrap(),
        BTreeMap::from([("/ok".to_string(), 1), ("/refused".to_string(), 1)])
    );
}
