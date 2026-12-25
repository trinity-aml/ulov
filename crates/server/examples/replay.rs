//! Сверка с jacred-go на любом каталоге Data — только на копии.
//!
//! ```text
//! (cd tools/server-golden && GOWORK=off GOPROXY=off go run . sample <Data> 300) > req.json
//! (cd tools/server-golden && GOWORK=off GOPROXY=off go run . run <Data> req.json) > go.json
//! cargo run --release -p ulov-server --example replay -- <Data> go.json
//! ```
//!
//! Конфиг — по умолчанию, как у `run`. Печатает расхождения; код выхода 1, если они есть.

#[path = "../tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use ulov_filedb::Db;
use ulov_filedb::tracks::TracksDb;
use ulov_server::{Server, VersionInfo};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, data, go] = args.as_slice() else {
        eprintln!("использование: replay <Data> <ответы Go.json>");
        std::process::exit(2);
    };
    let cfg = ulov_config::Config::defaults();
    let db = Arc::new(Db::new(cfg.clone(), data));
    db.rebuild_indexes().expect("rebuild_indexes");
    let tracks = Arc::new(TracksDb::new(data));
    tracks.load().expect("tracks");
    let version = VersionInfo {
        version: "dev".into(),
        git_sha: "unknown".into(),
        git_branch: "unknown".into(),
        build_date: String::new(),
    };
    let server = Server::new(cfg, db, tracks, version);
    let cases: Vec<support::Case> =
        serde_json::from_slice(&std::fs::read(go).expect("ответы Go")).expect("JSON ответов Go");
    let out = support::compare(&cases, |_| server.clone()).await;
    for f in &out.failures {
        println!("{f}");
    }
    println!(
        "{} запросов: {} без учёта порядка, {} без тела (у Go случаен состав), {} расхождений",
        cases.len(),
        out.unordered,
        out.unstable,
        out.failures.len()
    );
    if !out.failures.is_empty() {
        std::process::exit(1);
    }
}
