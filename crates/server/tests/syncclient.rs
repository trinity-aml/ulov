//! Клиент синхронизации против эталона Go (`tests/golden/syncclient.json`,
//! `tools/server-golden/syncclient.go`): тот же поддельный удалённый сервер,
//! один цикл `RunSyncCron`, затем запросы, файлы состояния, индекс и бакеты.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode, Uri};
use serde::Deserialize;
use serde_json::Value;
use ulov_filedb::{Bucket, Db, GoTime, Torrent, gotime, name_to_hash};
use ulov_server::synccron::SyncClient;

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

#[derive(Deserialize, Clone)]
struct Canned {
    status: u16,
    body: String,
}

#[derive(Deserialize)]
struct Seed {
    name: String,
    orig: String,
    at: String,
    rows: BTreeMap<String, Torrent>,
}

#[derive(Deserialize, PartialEq, Debug, Clone)]
struct Req {
    uri: String,
    #[serde(rename = "userAgent")]
    user_agent: String,
}

#[derive(Deserialize, PartialEq, Debug, Clone)]
struct MasterRow {
    key: String,
    #[serde(rename = "updateTime")]
    update_time: String,
    #[serde(rename = "fileTime")]
    file_time: String,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    #[serde(default)]
    config: String,
    #[serde(default, rename = "syncapiPrefix")]
    prefix: String,
    #[serde(default, rename = "syncapiSuffix")]
    suffix: String,
    #[serde(default)]
    lastsync: String,
    #[serde(default)]
    starsync: String,
    #[serde(default)]
    seed: Vec<Seed>,
    responses: HashMap<String, Canned>,
    requests: Vec<Req>,
    files: BTreeMap<String, String>,
    master: Option<Vec<MasterRow>>,
    buckets: BTreeMap<String, Bucket>,
}

/// Поддельный удалённый Ulov: заготовленные ответы по адресу, журнал запросов.
async fn fake_remote(responses: HashMap<String, Canned>) -> (String, Arc<Mutex<Vec<Req>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let log = log2.clone();
        let responses = responses.clone();
        async move {
            let pq = uri
                .path_and_query()
                .map(|p| p.as_str().to_string())
                .unwrap_or_default();
            let ua = headers
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            log.lock().unwrap().push(Req {
                uri: pq.clone(),
                user_agent: ua,
            });
            match responses.get(&pq) {
                Some(c) => (
                    StatusCode::from_u16(c.status).unwrap(),
                    [("content-type", "application/json")],
                    c.body.clone(),
                ),
                None => (
                    StatusCode::NOT_FOUND,
                    [("content-type", "text/plain")],
                    "404 page not found\n".to_string(),
                ),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, log)
}

/// Бакеты как JSON: числа сравниваются как записаны (целое float64 у обеих
/// сторон пишется целым), поэтому видна и потеря точности `encoding/json`.
fn as_json(b: &BTreeMap<String, Bucket>) -> Value {
    serde_json::to_value(b).unwrap()
}

struct Run {
    requests: Vec<Req>,
    files: BTreeMap<String, String>,
    master: Vec<MasterRow>,
    buckets: BTreeMap<String, Bucket>,
    /// Бакеты сразу после подготовки, до цикла.
    seeded: BTreeMap<String, Bucket>,
}

async fn run(sc: &Scenario, dir: &Path) -> Run {
    let (url, log) = fake_remote(sc.responses.clone()).await;
    let text = format!(
        "{}syncapi: \"{}{url}{}\"\n",
        sc.config, sc.prefix, sc.suffix
    );
    let (cfg, warnings) = ulov_config::parse(&text);
    assert!(warnings.is_empty(), "{warnings:?}");
    let data = dir.join("Data");
    let db = Arc::new(Db::new(cfg, &data));
    std::fs::create_dir_all(data.join("temp")).unwrap();
    let mut seeded = BTreeMap::new();
    for s in &sc.seed {
        let key = name_to_hash(&s.name, &s.orig);
        let rows: Bucket = s
            .rows
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone().into())))
            .collect();
        db.save_bucket(&key, rows, gotime::parse_rfc3339_strict(&s.at).unwrap());
        seeded.insert(key.clone(), db.open_read(&key).unwrap());
    }
    db.save_changes_to_file_now().unwrap();
    if !sc.lastsync.is_empty() {
        std::fs::write(data.join("temp/lastsync.txt"), &sc.lastsync).unwrap();
    }
    if !sc.starsync.is_empty() {
        std::fs::write(data.join("temp/starsync.txt"), &sc.starsync).unwrap();
    }
    let client = SyncClient::from_config(db.clone()).expect("syncapi");
    let start = GoTime::now();
    let (_tx, mut rx) = tokio::sync::watch::channel(false);
    let cycle = client.sync_cycle(&mut rx).await;
    assert!(!cycle.stopped);

    let mut files = BTreeMap::new();
    for name in ["lastsync.txt", "starsync.txt"] {
        let v = std::fs::read_to_string(data.join("temp").join(name))
            .unwrap_or_else(|_| "<none>".into());
        files.insert(name.to_string(), v);
    }
    let mut master = Vec::new();
    let mut buckets = BTreeMap::new();
    let mut entries: Vec<_> = db.master_entries().into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, info) in entries {
        let (ut, ft) = if info.update_time < start {
            (
                gotime::format_rfc3339_nano(info.update_time),
                info.file_time.to_string(),
            )
        } else {
            ("NOW".into(), "NOW".into())
        };
        master.push(MasterRow {
            key: key.clone(),
            update_time: ut,
            file_time: ft,
        });
        buckets.insert(key.clone(), db.open_read(&key).unwrap());
    }
    let requests = log.lock().unwrap().clone();
    Run {
        requests,
        files,
        master,
        buckets,
        seeded,
    }
}

/// Усечённая запись (`{sid, pir, url}`), как её присылает сервер.
fn is_stub(t: &Torrent) -> bool {
    t.keys()
        .all(|k| matches!(k.as_str(), "sid" | "pir" | "url"))
}

/// Осознанное отличие: усечённая запись обновляет `sid` и `pir` сохранённой
/// записи, а записи, которой у нас нет, не создаёт (Go кладёт её на место
/// полной). Ожидание Rust строится из Go-шного: на месте усечённой — запись,
/// какой она была до цикла, с `sid` и `pir` усечённой; ненайденные уходят, и
/// бакет, в котором ничего не осталось, — тоже.
fn csharp_stubs(sc: &mut Scenario, seeded: &BTreeMap<String, Bucket>) -> usize {
    let mut touched = 0;
    for (key, bucket) in sc.buckets.iter_mut() {
        let urls: Vec<String> = bucket.keys().cloned().collect();
        for url in urls {
            let Some(Some(t)) = bucket.get(&url) else {
                continue;
            };
            if !is_stub(t) {
                continue;
            }
            touched += 1;
            let stub = t.clone();
            match seeded.get(key).and_then(|b| b.get(&url)).cloned().flatten() {
                Some(mut rec) => {
                    let r = Arc::make_mut(&mut rec);
                    r.insert("sid".into(), stub.get("sid").cloned().unwrap_or(0.into()));
                    r.insert("pir".into(), stub.get("pir").cloned().unwrap_or(0.into()));
                    bucket.insert(url, Some(rec));
                }
                None => {
                    bucket.remove(&url);
                }
            }
        }
    }
    let empty: Vec<String> = sc
        .buckets
        .iter()
        .filter(|(_, b)| b.is_empty())
        .map(|(k, _)| k.clone())
        .collect();
    for k in &empty {
        sc.buckets.remove(k);
    }
    if let Some(m) = &mut sc.master {
        m.retain(|r| !empty.contains(&r.key));
    }
    touched
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_cycle_like_go() {
    let mut scenarios: Vec<Scenario> =
        serde_json::from_slice(&std::fs::read(golden().join("syncclient.json")).unwrap()).unwrap();
    assert!(scenarios.len() >= 17);
    let tmp = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    for sc in &mut scenarios {
        let got = run(sc, &tmp.path().join(&sc.name)).await;
        if sc.name == "stubs" {
            assert_eq!(
                csharp_stubs(sc, &got.seeded),
                4,
                "усечённых записей в эталоне"
            );
        }
        let n = &sc.name;
        if got.requests != sc.requests {
            failures.push(format!(
                "{n}: запросы\n  rust {:?}\n  go   {:?}",
                got.requests, sc.requests
            ));
        }
        if got.files != sc.files {
            failures.push(format!(
                "{n}: файлы\n  rust {:?}\n  go   {:?}",
                got.files, sc.files
            ));
        }
        let want_master = sc.master.clone().unwrap_or_default();
        if got.master != want_master {
            failures.push(format!(
                "{n}: индекс\n  rust {:?}\n  go   {want_master:?}",
                got.master
            ));
        }
        let (g, w) = (as_json(&got.buckets), as_json(&sc.buckets));
        if g != w {
            failures.push(format!(
                "{n}: бакеты\n  rust {}\n  go   {}",
                serde_json::to_string(&g).unwrap(),
                serde_json::to_string(&w).unwrap()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn seed_db(dir: &Path, config: &str, url: &str) -> Arc<Db> {
    let (cfg, warnings) = ulov_config::parse(&format!("{config}syncapi: \"{url}\"\n"));
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg, dir.join("Data")));
    let rec = |tracker: &str, url: &str, sid: i64| -> Arc<Torrent> {
        serde_json::json!({"trackerName": tracker, "url": url, "title": "Матрица / The Matrix (1999)",
            "name": "Матрица", "originalname": "The Matrix", "types": ["movie"], "sid": sid, "pir": 1,
            "magnet": "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "createTime": "2024-01-10T10:00:00Z", "updateTime": "2024-01-10T10:00:00Z"})
        .as_object()
        .unwrap()
        .clone()
        .into()
    };
    let bucket: Bucket = [
        (
            "http://rutor.test/1".to_string(),
            Some(rec("rutor", "http://rutor.test/1", 10)),
        ),
        (
            "http://kinozal.test/1".to_string(),
            Some(rec("kinozal", "http://kinozal.test/1", 15)),
        ),
    ]
    .into_iter()
    .collect();
    db.save_bucket(
        "матрица:thematrix",
        bucket,
        gotime::parse_rfc3339_strict("2025-01-01T00:00:00Z").unwrap(),
    );
    db.save_changes_to_file_now().unwrap();
    db
}

fn page(next: bool, cols: Value) -> Canned {
    Canned {
        status: 200,
        body: serde_json::json!({"nextread": next, "collections": cols}).to_string(),
    }
}

fn stub(url: &str, sid: i64, pir: i64) -> Value {
    serde_json::json!({"sid": sid, "pir": pir, "url": url})
}

fn col(key: &str, ft: i64, torrents: Value) -> Value {
    serde_json::json!({"Key": key, "Value": {"time": "2025-06-01T12:00:00Z", "fileTime": ft, "torrents": torrents}})
}

/// spidr: усечённые записи обновляют `sid` и `pir` сохранённых (фильтр
/// `synctrackers` — по сохранённой записи), ненайденные не создаются, полные
/// записываются без фильтров. Курсор — `fileTime` последней коллекции как есть.
#[tokio::test(flavor = "multi_thread")]
async fn spidr_updates_peers_of_stored_records() {
    let dune = serde_json::json!({"trackerName": "nnmclub", "url": "http://nnm.test/d", "title": "Дюна",
        "name": "Дюна", "originalname": "Dune", "types": ["movie"], "sid": 3, "pir": 1,
        "magnet": "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "updateTime": "2021-11-01T00:00:00Z"});
    let responses = HashMap::from([
        (
            "/sync/conf".to_string(),
            Canned {
                status: 200,
                body: r#"{"fbd":true,"spidr":true}"#.into(),
            },
        ),
        (
            "/sync/fdb/torrents?time=-1&spidr=true".to_string(),
            page(
                true,
                serde_json::json!([
                    col(
                        "матрица:thematrix",
                        504911232000000777,
                        serde_json::json!({
                            "http://rutor.test/1": stub("http://rutor.test/1", 30, 4),
                            "http://kinozal.test/1": stub("http://kinozal.test/1", 99, 9),
                            "http://rutor.test/new": stub("http://rutor.test/new", 5, 5),
                            "": {"sid": 1},
                        })
                    ),
                    col(
                        "нет:none",
                        504911232000000888,
                        serde_json::json!({
                            "http://rutor.test/z": stub("http://rutor.test/z", 1, 1),
                        })
                    ),
                ]),
            ),
        ),
        (
            "/sync/fdb/torrents?time=504911232000000888&spidr=true".to_string(),
            page(
                false,
                serde_json::json!([col(":", 7, serde_json::json!({"http://nnm.test/d": dune}))]),
            ),
        ),
    ]);
    let (url, log) = fake_remote(responses).await;
    let tmp = tempfile::tempdir().unwrap();
    let db = seed_db(tmp.path(), "synctrackers:\n  - rutor\n", &format!("{url}/"));
    let client = SyncClient::from_config(db.clone()).unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let cycle = client.spidr_cycle(&rx).await;
    let uris: Vec<String> = log.lock().unwrap().iter().map(|r| r.uri.clone()).collect();
    assert_eq!(
        uris,
        [
            "/sync/conf",
            "/sync/fdb/torrents?time=-1&spidr=true",
            "/sync/fdb/torrents?time=504911232000000888&spidr=true",
        ]
    );
    assert_eq!(
        (
            cycle.imported,
            cycle.stubs.stubs,
            cycle.stubs.changed,
            cycle.stubs.not_found
        ),
        (1, 5, 1, 3)
    );
    let b = db.open_read("матрица:thematrix").unwrap();
    let r = b["http://rutor.test/1"].as_ref().unwrap();
    assert_eq!((r["sid"].as_i64(), r["pir"].as_i64()), (Some(30), Some(4)));
    assert_eq!(r["title"], "Матрица / The Matrix (1999)");
    assert!(r["magnet"].as_str().unwrap().starts_with("magnet:"));
    let k = b["http://kinozal.test/1"].as_ref().unwrap();
    assert_eq!((k["sid"].as_i64(), k["pir"].as_i64()), (Some(15), Some(1)));
    assert_eq!(b.len(), 2);
    assert!(!db.has_key("нет:none"));
    let d = db.open_read("дюна:dune").unwrap();
    assert_eq!(
        d["http://nnm.test/d"].as_ref().unwrap()["trackerName"],
        "nnmclub"
    );
}

/// spidr не идёт, если удалённый сервер его не объявил.
#[tokio::test(flavor = "multi_thread")]
async fn spidr_needs_the_remote_to_offer_it() {
    let responses = HashMap::from([(
        "/sync/conf".to_string(),
        Canned {
            status: 200,
            body: r#"{"fbd":true}"#.into(),
        },
    )]);
    let (url, log) = fake_remote(responses).await;
    let tmp = tempfile::tempdir().unwrap();
    let db = seed_db(tmp.path(), "", &url);
    let client = SyncClient::from_config(db).unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let cycle = client.spidr_cycle(&rx).await;
    assert!(cycle.conf_error);
    assert_eq!(log.lock().unwrap().len(), 1);
}

/// Остановка в паузе между пачками: цикл сразу кончается, курсоры не пишутся
/// (Go при отмене контекста тоже выходит, ничего не записав).
#[tokio::test(flavor = "multi_thread")]
async fn stop_between_batches_writes_no_state() {
    let responses = HashMap::from([
        (
            "/sync/conf".to_string(),
            Canned {
                status: 200,
                body: r#"{"fbd":true}"#.into(),
            },
        ),
        (
            "/sync/fdb/torrents?time=-1&start=-1".to_string(),
            page(
                true,
                serde_json::json!([col(
                    "матрица:thematrix",
                    1000,
                    serde_json::json!({
                        "http://rutor.test/1": stub("http://rutor.test/1", 40, 2),
                    })
                )]),
            ),
        ),
    ]);
    let (url, log) = fake_remote(responses).await;
    let tmp = tempfile::tempdir().unwrap();
    let db = seed_db(tmp.path(), "", &url);
    let client = SyncClient::from_config(db.clone()).unwrap();
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    tx.send(true).unwrap();
    let cycle = client.sync_cycle(&mut rx).await;
    assert!(cycle.stopped);
    assert_eq!(log.lock().unwrap().len(), 2);
    assert!(!tmp.path().join("Data/temp/lastsync.txt").exists());
    assert!(!tmp.path().join("Data/temp/starsync.txt").exists());
    let b = db.open_read("матрица:thematrix").unwrap();
    assert_eq!(
        b["http://rutor.test/1"].as_ref().unwrap()["sid"].as_i64(),
        Some(40)
    );
}

/// Озвучки и языки записи с дорожками считаются при загрузке: сервер прислал
/// их посчитанными без дорожек. Остальные записи — как есть.
#[tokio::test(flavor = "multi_thread")]
async fn voices_come_from_the_tracks_of_a_synced_record() {
    let rec = |id: &str, ffprobe: Value| {
        serde_json::json!({"trackerName": "rutor", "url": format!("http://rutor.test/{id}"),
            "title": "Дюна / Dune (2021) BDRip 1080p", "name": "Дюна", "originalname": "Dune",
            "_sn": "дюна", "_so": "dune", "quality": 2160, "types": ["movie"], "sid": 3, "pir": 1,
            "voices": ["МИР"], "languages": ["ukr"], "ffprobe": ffprobe,
            "magnet": "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "updateTime": "2021-11-01T00:00:00Z"})
    };
    let tracks = serde_json::json!([
        {"codec_type": "audio", "tags": {"title": "Dub | Пифагор", "language": "rus"}},
        {"codec_type": "audio", "tags": {"title": "Original", "language": "eng"}},
    ]);
    let rows = |ids: [&str; 3]| {
        serde_json::json!({
            format!("http://rutor.test/{}", ids[0]): rec(ids[0], tracks.clone()),
            format!("http://rutor.test/{}", ids[1]): rec(ids[1], serde_json::json!([])),
            format!("http://rutor.test/{}", ids[2]): rec(ids[2], Value::Null),
        })
    };
    let responses = HashMap::from([
        (
            "/sync/conf".to_string(),
            Canned {
                status: 200,
                body: r#"{"fbd":true}"#.into(),
            },
        ),
        (
            "/sync/fdb/torrents?time=-1&start=-1".to_string(),
            // С ключом коллекции (`import_collection`) и без него
            // (`import_torrent`).
            page(
                false,
                serde_json::json!([
                    col("дюна:dune", 1000, rows(["1", "2", "3"])),
                    col(":", 1001, rows(["4", "5", "6"])),
                ]),
            ),
        ),
    ]);
    let (url, _) = fake_remote(responses).await;
    let tmp = tempfile::tempdir().unwrap();
    let db = seed_db(tmp.path(), "", &url);
    let client = SyncClient::from_config(db.clone()).unwrap();
    let (_tx, mut rx) = tokio::sync::watch::channel(false);
    client.sync_cycle(&mut rx).await;
    let b = db.open_read("дюна:dune").unwrap();
    assert_eq!(b.len(), 6);
    for (id, voices, languages) in [
        ("1", "Пифагор", &["eng", "rus"][..]),
        ("2", "МИР", &["ukr"]),
        ("3", "МИР", &["ukr"]),
        ("4", "Пифагор", &["eng", "rus"]),
        ("5", "МИР", &["ukr"]),
        ("6", "МИР", &["ukr"]),
    ] {
        let r = b[&format!("http://rutor.test/{id}")].as_ref().unwrap();
        assert_eq!(r["voices"], serde_json::json!([voices]), "{id}");
        assert_eq!(r["languages"], serde_json::json!(languages), "{id}");
        assert_eq!(r["quality"], 2160, "{id}");
    }
}

/// Без `syncapi` (или из одних пробелов и `/`) клиента нет.
#[test]
fn no_client_without_syncapi() {
    for api in ["", "  ", " // "] {
        let (cfg, _) = ulov_config::parse(&format!("syncapi: \"{api}\"\n"));
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            SyncClient::from_config(Arc::new(Db::new(cfg, tmp.path()))).is_none(),
            "{api:?}"
        );
    }
}
