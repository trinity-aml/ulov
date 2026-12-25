//! Общее для тестов и примера `dump`: чтение каталога Data в тот же JSON,
//! что строит `go run . dump` в tools/fdb-golden.
#![allow(dead_code)]

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use serde_json::{Map, Value, json};
use ulov_filedb::{Db, gotime};

/// Читает каталог Data так же, как jacred-go при запуске; ничего в нём не меняет.
pub fn dump(data_dir: &Path) -> Value {
    let db = Db::new(ulov_config::Config::defaults(), data_dir);
    if let Err(e) = db.rebuild_indexes() {
        return json!({ "rebuildError": e.to_string() });
    }
    let mut master = Map::new();
    let mut buckets = Map::new();
    for (key, ti) in db.master_entries() {
        master.insert(
            key.clone(),
            json!({ "updateTime": gotime::format_rfc3339_nano(ti.update_time), "fileTime": ti.file_time }),
        );
        let entry = match db.open_read_no_cache(&key) {
            Ok(b) => json!({ "bucket": b }),
            Err(e) if e.is_not_found() => json!({ "error": "notfound" }),
            Err(e) if e.is_corrupt() => json!({ "error": "corrupt" }),
            Err(_) => json!({ "error": "other" }),
        };
        buckets.insert(key, entry);
    }
    let ordered: Vec<String> = db
        .ordered_master_entries()
        .iter()
        .map(|e| e.key.to_string())
        .collect();
    json!({
        "master": master,
        "fast": db.fast_db(),
        "ordered": ordered,
        "lastUpdate": db.last_update_db(),
        "buckets": buckets,
    })
}

/// Копирует дерево каталогов.
pub fn copy_dir(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Распакованное содержимое gzip-файла.
pub fn gunzip(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(fs::File::open(path).unwrap())
        .read_to_end(&mut out)
        .unwrap();
    out
}
