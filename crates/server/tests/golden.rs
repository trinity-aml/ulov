//! Сверка ответов с настоящим сервером jacred-go.
//!
//! `tests/golden/responses.json` построен `tools/server-golden`: запросы по
//! порядку и ответы `s.Handler()` jacred-go на каталоге `tests/golden/data`.
//! Здесь те же запросы по тому же порядку (кэш ответов тоже должен совпасть)
//! идут в Rust-сервер на копии того же каталога. Правила сравнения — в
//! `support/mod.rs`.

mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ulov_config::{Config, parse_into};
use ulov_fetch::CfAuto;
use ulov_filedb::Db;
use ulov_filedb::tracks::TracksDb;
use ulov_server::{Server, VersionInfo};

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

/// Сервер варианта в рабочем каталоге `work` (как у Go: `init.yaml` и
/// `crontab` — там, база — в `work/Data`).
fn server(variant: &str, work: &Path) -> Arc<Server> {
    let dir = &work.join("Data");
    copy_dir(&golden().join("data"), dir);
    let crontab = golden().join(format!("{variant}.crontab"));
    if crontab.exists() {
        std::fs::copy(&crontab, work.join("crontab")).unwrap();
    }
    // Как main: Data/temp есть с запуска (туда пишется stats.json).
    std::fs::create_dir_all(dir.join("temp")).unwrap();
    let text = std::fs::read_to_string(golden().join(format!("{variant}.init.yaml"))).unwrap();
    let mut cfg = Config::defaults();
    // Браузер по умолчанию у Go — `auto`, здесь — CloakBrowser.
    cfg.flaresolverr_go = Default::default();
    let warnings = parse_into(&text, &mut cfg);
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg.clone(), dir));
    db.rebuild_indexes().unwrap();
    let tracks = Arc::new(TracksDb::new(dir));
    tracks.load().unwrap();
    let version = VersionInfo {
        version: "dev".into(),
        git_sha: "unknown".into(),
        git_branch: "unknown".into(),
        build_date: String::new(),
    };
    let s = Server::new(cfg, db, tracks, version);
    s.set_work_dir(work);
    // Значки сайта свои, а на этих двух файлах эталон проверяет диапазоны.
    s.set_wwwroot(golden().join("wwwroot"));
    s.set_cf_auto(CfAuto::open(Some(dir.join("temp").join("cf_auto.json"))));
    s
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_like_go() {
    let cases: Vec<support::Case> =
        serde_json::from_slice(&std::fs::read(golden().join("responses.json")).unwrap()).unwrap();
    // Логотип jacred: здесь такого файла нет.
    let (logo, cases): (Vec<_>, Vec<_>) = cases
        .into_iter()
        .partition(|c| c.url.ends_with("/img/jacred.png"));
    assert_eq!(logo.len(), 1);
    let tmp = tempfile::tempdir().unwrap();
    let mut servers: HashMap<String, Arc<Server>> = HashMap::new();
    let outcome = support::compare(&cases, |variant| {
        servers
            .entry(variant.to_string())
            .or_insert_with(|| server(variant, &tmp.path().join(variant)))
            .clone()
    })
    .await;
    let f = &outcome.failures;
    assert!(f.is_empty(), "{} расхождений:\n{}", f.len(), f.join("\n"));
}
