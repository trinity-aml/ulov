//! Осознанные отличия `/dev/*` от Go, которых эталон `dev.rs` не покрывает: в
//! Go эти случаи теряют записи или вешают процесс, и сравнивать там не с чем.
//! Поведение Go для каждого проверено на jacred-go (см. `crates/server/src/dev.rs`).
//! В конце — случаи, которые эталону недоступны (другой конфиг, кэш бакетов);
//! там поведение — как в Go по исходнику `server/admin.go`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, Method};
use serde_json::{Value, json};
use ulov_filedb::tracks::TracksDb;
use ulov_filedb::{Bucket, Db, GoTime, Torrent, name_to_hash};
use ulov_server::{Request, Server, VersionInfo};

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

async fn get(s: &Arc<Server>, url: &str) -> (u16, Value) {
    let req = Request::from_target(
        Method::GET,
        url,
        HeaderMap::new(),
        Some("127.0.0.1".parse().unwrap()),
    )
    .unwrap();
    let r = tokio::time::timeout(Duration::from_secs(20), s.handle(req))
        .await
        .expect("обработчик завис");
    (r.status, serde_json::from_slice(&r.body).unwrap())
}

fn rec(tracker: &str, url: &str, name: &str, orig: &str, updated: &str) -> Torrent {
    let Value::Object(t) = json!({
        "trackerName": tracker, "url": url, "title": format!("{name} / {orig}"),
        "name": name, "originalname": orig, "types": ["movie"],
        "createTime": updated, "updateTime": updated, "sid": 1, "pir": 0,
    }) else {
        unreachable!()
    };
    t
}

fn put(db: &Db, name: &str, orig: &str, rows: Vec<(String, Option<Torrent>)>) -> String {
    let key = name_to_hash(name, orig);
    let rows = rows.into_iter().map(|(url, t)| (url, t.map(Arc::new)));
    db.save_bucket(&key, rows.collect::<Bucket>(), GoTime::now());
    key
}

const T1: &str = "2024-03-01T00:00:00Z";
const T2: &str = "2024-06-01T00:00:00Z";

/// Go переименовывает записи прямо в обходе карты, и в бакете больше чем из 8
/// записей переименованная встречается снова и удаляется как дубль самой себя
/// (замер: из 20 записей kinozal теряется до 11, из 20 animelayer — до 10).
#[tokio::test(flavor = "multi_thread")]
async fn renames_in_a_big_bucket_lose_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    let n = 20;
    let rows = |tracker: &str, url: &dyn Fn(usize) -> String| {
        (0..n)
            .map(|i| (url(i), Some(rec(tracker, &url(i), "Много", "Many", T1))))
            .collect::<Vec<_>>()
    };
    let kz = put(
        &s.db,
        "Много",
        "Many",
        rows("kinozal", &|i| {
            format!("http://kinozal.tv/details.php?id={i}")
        }),
    );
    let al = put(
        &s.db,
        "Много2",
        "Many2",
        rows("animelayer", &|i| {
            format!("http://animelayer.ru/torrent/{i:04x}a/")
        }),
    );
    let sz = put(
        &s.db,
        "Много3",
        "Many3",
        rows("selezen", &|i| {
            format!("http://selezen.top/relizy-ot-selezen/{i}-x.html")
        }),
    );
    s.db.save_changes_to_file_now().unwrap();

    for (path, key, host) in [
        ("/dev/fixkinozalurls", &kz, "https://kinozal.tv/"),
        (
            "/dev/fixanimelayerduplicates",
            &al,
            "https://animelayer.ru/",
        ),
        ("/dev/fixselezenurls", &sz, "https://use.selezen.club/"),
    ] {
        let (code, body) = get(&s, path).await;
        assert_eq!(code, 200);
        assert_eq!(body["urlsFixed"], n, "{path}: {body}");
        assert_eq!(body["duplicatesRemoved"], 0, "{path}: {body}");
        let b = s.db.open_read(key).unwrap();
        assert_eq!(b.len(), n, "{path}");
        for (url, t) in &b {
            assert!(url.starts_with(host), "{url}");
            assert_eq!(t.as_ref().unwrap()["url"], url.as_str());
        }
    }
}

/// Пара `http://` и `https://` одной раздачи animelayer: Go кладёт первую
/// поверх второй и удаляет обе как дубли (100 прогонов из 100), отвечая
/// `{"duplicatesRemoved":1,"urlsFixed":1}`. Здесь остаётся та, что новее.
#[tokio::test(flavor = "multi_thread")]
async fn an_animelayer_http_https_pair_keeps_the_newer() {
    for (old, new) in [("http", "https"), ("https", "http")] {
        let tmp = tempfile::tempdir().unwrap();
        let s = server(tmp.path(), "");
        let u = |scheme: &str| format!("{scheme}://animelayer.ru/torrent/abc123/");
        let mut newer = rec("animelayer", &u(new), "Аниме", "Anime", T2);
        newer.insert("sid".into(), json!(9));
        let key = put(
            &s.db,
            "Аниме",
            "Anime",
            vec![
                (
                    u(old),
                    Some(rec("animelayer", &u(old), "Аниме", "Anime", T1)),
                ),
                (u(new), Some(newer)),
            ],
        );
        s.db.save_changes_to_file_now().unwrap();
        let (_, body) = get(&s, "/dev/fixanimelayerduplicates").await;
        assert_eq!(
            body,
            json!({"ok": true, "urlsFixed": 1, "duplicatesRemoved": 1})
        );
        let b = s.db.open_read(&key).unwrap();
        let only: Vec<_> = b.iter().collect();
        assert_eq!(only.len(), 1, "{b:?}");
        assert_eq!(only[0].0, &u("https"));
        let t = only[0].1.as_ref().unwrap();
        assert_eq!(t["sid"], 9, "осталась старая: {t:?}");
        assert_eq!(t["url"], u("https"));
    }
}

/// Go переносит запись в другой бакет, держа замок прежнего ключа: если ключи
/// в одной группе замков, процесс зависает, а `removebucket` с переносом в тот
/// же ключ зависает всегда. Здесь перенос — после того, как замок отпущен.
#[tokio::test(flavor = "multi_thread")]
async fn a_migration_into_the_same_lock_group_does_not_hang() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    let key = put(
        &s.db,
        "Тот же",
        "Same",
        vec![(
            "https://rutor.test/1".into(),
            Some(rec("rutor", "https://rutor.test/1", "Тот же", "Same", T1)),
        )],
    );
    s.db.save_changes_to_file_now().unwrap();
    let (code, body) = get(
        &s,
        "/dev/removebucket?key=%D1%82%D0%BE%D1%82%D0%B6%D0%B5:same&migrateName=%D0%A2%D0%BE%D1%82%20%D0%B6%D0%B5&migrateOriginalname=Same",
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["newKey"], key.as_str());
    assert_eq!(body["migrated"], 1);
    let b = s.db.open_read(&key).unwrap();
    assert_eq!(b.len(), 1, "запись вернулась в тот же бакет: {b:?}");
}

/// Запись без поля `url`: Go убирает её из бакета, а `MigrateTorrentToNewKey`
/// с пустым адресом ничего не пишет — запись пропадает. Здесь она переносится
/// под адресом, под которым лежала.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_without_url_survives_a_migration() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    let mut t = rec("rutor", "", "Другое", "Other", T1);
    t.remove("url");
    let src = put(
        &s.db,
        "Своё",
        "Own",
        vec![("https://rutor.test/nourl".into(), Some(t))],
    );
    s.db.save_changes_to_file_now().unwrap();
    let (_, body) = get(&s, "/dev/fixemptysearchfields").await;
    assert_eq!(body["migrated"], 1, "{body}");
    assert!(s.db.open_read(&src).unwrap().is_empty());
    let dst = s.db.open_read(&name_to_hash("Другое", "Other")).unwrap();
    assert!(dst.contains_key("https://rutor.test/nourl"), "{dst:?}");
}

/// Go чистит `null` в файле мимо несохранённой версии бакета (при записи на
/// диск они вернутся) и затем перечитывает индекс с диска, теряя всё
/// сохранённое после последней записи `masterDb.bz`. Здесь меняется последняя
/// версия, а индекс не трогается.
#[tokio::test(flavor = "multi_thread")]
async fn remove_null_values_edits_the_pending_version() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    let saved = put(
        &s.db,
        "Записан",
        "Saved",
        vec![
            ("https://rutor.test/a".into(), None),
            (
                "https://rutor.test/b".into(),
                Some(rec("rutor", "https://rutor.test/b", "Записан", "Saved", T1)),
            ),
        ],
    );
    s.db.save_changes_to_file_now().unwrap();
    // Не записан на диск и не попал в masterDb.bz.
    let pending = put(
        &s.db,
        "Ждёт",
        "Pending",
        vec![
            ("https://rutor.test/c".into(), None),
            (
                "https://rutor.test/d".into(),
                Some(rec("rutor", "https://rutor.test/d", "Ждёт", "Pending", T1)),
            ),
        ],
    );
    assert!(s.db.has_unflushed(&pending));
    let (code, body) = get(&s, "/dev/removenullvalues").await;
    assert_eq!(code, 200);
    assert_eq!(body, json!({"ok": true, "removed": 2, "affectedFiles": 2}));
    for key in [&saved, &pending] {
        let b = s.db.open_read(key).unwrap();
        assert_eq!(b.len(), 1, "{key}: {b:?}");
        assert!(b.values().all(Option::is_some));
        assert!(
            s.db.master_keys_where(|k| k == key.as_str()).len() == 1,
            "{key} пропал из индекса"
        );
    }
    let raw = std::fs::read(s.db.path_db(&pending)).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&raw[..]), &mut text).unwrap();
    assert!(!text.contains("null"), "{text}");
}

/// Бакет, у которого есть несохранённая версия, не восстанавливается: она
/// легла бы поверх. Так и в Go; эталон этого не видит (каждый запрос `/dev`
/// пишет базу на диск).
#[tokio::test(flavor = "multi_thread")]
async fn restore_refuses_a_bucket_with_unflushed_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    let key = put(
        &s.db,
        "Ждёт",
        "Pending",
        vec![(
            "https://rutor.test/x".into(),
            Some(rec("rutor", "https://rutor.test/x", "Ждёт", "Pending", T1)),
        )],
    );
    let (code, body) = get(
        &s,
        &format!(
            "/dev/restorebucket?key={}",
            ulov_filedb::gourl::query_escape(key.as_bytes())
        ),
    )
    .await;
    assert_eq!(code, 500);
    assert_eq!(
        body["error"],
        format!(
            "filedb: {key} has unflushed changes — run /jsondb/save first, or they would overwrite the restore"
        )
    );
}

/// Go строит название из названия вместе с хвостом « | трекер» и дописывает
/// хвост ещё раз: каждое выполнение удлиняет названия всех раздач knaben. Здесь
/// хвост один, и второе выполнение ничего не меняет.
#[tokio::test(flavor = "multi_thread")]
async fn fix_knaben_names_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    let mut t = rec(
        "knaben",
        "https://knaben.test/1",
        "Old Film 2019 1080P",
        "Old Film 2019 1080P",
        T1,
    );
    t.insert("title".into(), json!("Old Film 2019 1080P | rutracker"));
    put(
        &s.db,
        "Old Film 2019 1080P",
        "Old Film 2019 1080P",
        vec![("https://knaben.test/1".into(), Some(t))],
    );
    s.db.save_changes_to_file_now().unwrap();
    let (_, first) = get(&s, "/dev/fixknabennames").await;
    assert_eq!(
        first,
        json!({"ok": true, "processed": 1, "updated": 1, "migrated": 1})
    );
    let (_, second) = get(&s, "/dev/fixknabennames").await;
    assert_eq!(
        second,
        json!({"ok": true, "processed": 1, "updated": 0, "migrated": 0})
    );
    let b =
        s.db.open_read(&name_to_hash("Old Film", "Old Film"))
            .unwrap();
    let t = b["https://knaben.test/1"].as_ref().unwrap();
    assert_eq!(t["title"], "Old Film 2019 1080p | rutracker");
    assert_eq!(t["relased"], 2019);
}

/// Go показывает первые 30 знаков куки; здесь — только имена.
#[tokio::test(flavor = "multi_thread")]
async fn testfetch_shows_cookie_names_only() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(
        tmp.path(),
        "Rutor:\n  host: \"http://127.0.0.1:1\"\n  cookie: \"sid=secret1; cf_clearance=secret2\"\n",
    );
    let (code, body) = get(&s, "/dev/testfetch?tracker=rutor&nocookie=true").await;
    assert_eq!(code, 200);
    assert_eq!(body["cookiePreview"], "sid=…; cf_clearance=…");
    assert!(!body.to_string().contains("secret"), "{body}");
}

/// Как в Go: запись `null` убирается при любом переписывании, и бакет, в
/// котором больше ничего не поменялось, всё равно сохраняется.
#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_with_only_a_null_is_rewritten() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    let key = put(
        &s.db,
        "Нуль",
        "Null",
        vec![
            ("https://rutor.test/null".into(), None),
            (
                "https://rutor.test/ok".into(),
                Some(rec("rutor", "https://rutor.test/ok", "Нуль", "Null", T1)),
            ),
        ],
    );
    s.db.save_changes_to_file_now().unwrap();
    let (_, body) = get(&s, "/dev/updatesize").await;
    assert_eq!(body, json!({"ok": true, "updated": 0}));
    let b = s.db.open_read(&key).unwrap();
    assert_eq!(b.len(), 1, "{b:?}");
}

/// Как в Go: без `Selezen.host` (или с адресом без хоста) адреса переносятся на
/// `selezen.top`.
#[tokio::test(flavor = "multi_thread")]
async fn selezen_urls_default_to_selezen_top() {
    for yaml in [
        "Selezen:\n  host: \"\"\n",
        "Selezen:\n  host: \"/nohost\"\n",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let s = server(tmp.path(), yaml);
        let u = "http://use.selezen.club/relizy-ot-selezen/1-a.html";
        let key = put(
            &s.db,
            "Селезень",
            "Selezen",
            vec![(u.into(), Some(rec("selezen", u, "Селезень", "Selezen", T1)))],
        );
        s.db.save_changes_to_file_now().unwrap();
        let (_, body) = get(&s, "/dev/fixselezenurls").await;
        assert_eq!(body["urlsFixed"], 1, "{yaml}: {body}");
        let b = s.db.open_read(&key).unwrap();
        assert!(
            b.contains_key("https://selezen.top/relizy-ot-selezen/1-a.html"),
            "{yaml}: {b:?}"
        );
    }
}

const EVERCACHE: &str = "evercache:\n  enable: true\n  validHour: 1\n";

/// С кэшем бакетов: чтение после `removenullvalues` не отдаёт старую версию.
#[tokio::test(flavor = "multi_thread")]
async fn remove_null_values_drops_the_cached_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), EVERCACHE);
    let key = put(
        &s.db,
        "Кэш",
        "Cache",
        vec![
            ("https://rutor.test/null".into(), None),
            (
                "https://rutor.test/ok".into(),
                Some(rec("rutor", "https://rutor.test/ok", "Кэш", "Cache", T1)),
            ),
        ],
    );
    s.db.save_changes_to_file_now().unwrap();
    assert_eq!(s.db.open_read(&key).unwrap().len(), 2);
    let (_, body) = get(&s, "/dev/removenullvalues").await;
    assert_eq!(body["removed"], 1, "{body}");
    assert_eq!(s.db.open_read(&key).unwrap().len(), 1);
}

/// `updatedetails` считает озвучки и языки заново и у обработанной записи (Go
/// обновляет ей только размер): так старые записи получают озвучки по словарю.
/// Дорожки — из `Data/tracks`.
#[tokio::test(flavor = "multi_thread")]
async fn update_details_recomputes_voices() {
    const HASH: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567";
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("Data/tracks").join(&HASH[..2]);
    std::fs::create_dir_all(dir.join(&HASH[2..3])).unwrap();
    let body = json!({"streams": [{"codec_type": "audio", "tags": {"title": "MVO Kerob"}}]});
    std::fs::write(dir.join(&HASH[2..3]).join(&HASH[3..]), body.to_string()).unwrap();
    let s = server(tmp.path(), "");
    s.tracks.load().unwrap();
    let url = "https://rutor.test/1";
    let mut t = rec("rutor", url, "Монстры", "Monsters", T1);
    for (k, v) in [
        ("title", json!("Монстры / Monsters (2020) 1080p | FoxLife")),
        ("magnet", json!(format!("magnet:?xt=urn:btih:{HASH}"))),
        ("sizeName", json!("1 GB")),
        ("_sn", json!("монстры")),
        ("quality", json!(720)),
        ("voices", json!(["НСТ"])),
        ("languages", json!(["ukr"])),
    ] {
        t.insert(k.into(), v);
    }
    let key = put(&s.db, "Монстры", "Monsters", vec![(url.into(), Some(t))]);
    assert_eq!(
        s.db.open_read(&key).unwrap()[url].as_ref().unwrap()["voices"],
        json!(["НСТ"])
    );
    let (_, body) = get(&s, "/dev/updatedetails").await;
    assert_eq!(body, json!({"ok": true, "updated": 1}));
    let b = s.db.open_read(&key).unwrap();
    let t = b[url].as_ref().unwrap();
    assert_eq!(t["voices"], json!(["Fox Life", "Kerob"]));
    assert_eq!(t["languages"], json!(["rus"]));
    assert_eq!(
        (&t["quality"], &t["size"]),
        (&json!(720), &json!(1_073_741_824))
    );
    // Второй раз менять нечего: время записи прежнее.
    let (_, body) = get(&s, "/dev/updatedetails").await;
    assert_eq!(body, json!({"ok": true, "updated": 0}));
    assert_eq!(s.db.open_read(&key).unwrap(), b);
}

/// Массовый обход пишет на диск порциями. У Go все изменённые бакеты ждут в памяти,
/// и на базе в 593 тысячи бакетов это больше 16 ГБ.
#[tokio::test(flavor = "multi_thread")]
async fn bulk_rewrites_do_not_pile_up_in_memory() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), "");
    for i in 0..1200 {
        let url = format!("https://rutor.test/{i}");
        let t = rec("rutor", &url, &format!("Имя {i}"), "Name", T1);
        put(&s.db, &format!("Имя {i}"), "Name", vec![(url, Some(t))]);
    }
    assert_eq!(s.db.flush_dirty_buckets(), 1200);
    for op in ["resetchecktime", "fixknabennames"] {
        let job = tokio::spawn({
            let s = s.clone();
            async move { get(&s, &format!("/dev/{op}")).await.0 }
        });
        let mut most = 0;
        while !job.is_finished() {
            most = most.max(s.db.dirty_count());
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
        assert_eq!(job.await.unwrap(), 200);
        assert!(most <= 510, "{op}: в памяти {most} бакетов");
        // Для второго обхода — раздачи, которые он переносит в другие бакеты.
        for i in 0..1200 {
            let url = format!("https://knaben.test/{i}");
            let t = rec("knaben", &url, &format!("Имя {i}"), "Name", T1);
            put(&s.db, &format!("Имя {i}"), "Name", vec![(url, Some(t))]);
        }
        s.db.flush_dirty_buckets();
    }
}

/// С кэшем бакетов: чтение после восстановления отдаёт копию из снимка.
#[tokio::test(flavor = "multi_thread")]
async fn restore_drops_the_cached_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let s = server(tmp.path(), EVERCACHE);
    let row = |u: &str| (u.to_owned(), Some(rec("rutor", u, "Кэш", "Cache", T1)));
    // Первая запись на диск делает снимок дня: в нём одна раздача.
    let key = put(&s.db, "Кэш", "Cache", vec![row("https://rutor.test/1")]);
    s.db.save_changes_to_file_now().unwrap();
    put(
        &s.db,
        "Кэш",
        "Cache",
        vec![row("https://rutor.test/1"), row("https://rutor.test/2")],
    );
    s.db.save_changes_to_file_now().unwrap();
    assert_eq!(s.db.open_read(&key).unwrap().len(), 2);
    let (code, body) = get(
        &s,
        &format!(
            "/dev/restorebucket?key={}",
            ulov_filedb::gourl::query_escape(key.as_bytes())
        ),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["records"], 1);
    assert_eq!(s.db.open_read(&key).unwrap().len(), 1);
}
