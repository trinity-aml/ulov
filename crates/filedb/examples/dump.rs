//! Сверка с jacred-go на каталоге Data, который нельзя класть в репозиторий.
//!
//!   cargo run -p ulov-filedb --example dump -- dump <Data>      # JSON в stdout, как `go run . dump`
//!   cargo run -p ulov-filedb --example dump -- rewrite <Data>   # переписать все бакеты и индекс
//!
//! `rewrite` читает каждый бакет из индекса и сохраняет его обратно с прежним
//! временем, затем пишет индекс: после этого все файлы записаны Rust, и Go-шный
//! `dump` должен выдать то же, что до перезаписи. Портит каталог — только на копии.

#[path = "../tests/support/mod.rs"]
mod support;

use std::path::Path;

use ulov_filedb::Db;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, dir] if cmd == "dump" => {
            let v = support::dump(Path::new(dir));
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
        }
        [cmd, dir] if cmd == "rewrite" => {
            let db = Db::new(ulov_config::Config::defaults(), dir);
            db.rebuild_indexes().expect("rebuild");
            let (mut ok, mut failed) = (0, 0);
            for e in db.unordered_master_entries() {
                match db.open_read_no_cache(&e.key) {
                    Ok(b) if !b.is_empty() => {
                        db.save_bucket(&e.key, b, e.value.update_time);
                        ok += 1;
                    }
                    _ => failed += 1,
                }
            }
            db.save_changes_to_file_now().expect("save");
            eprintln!("переписано бакетов: {ok}, пропущено (пустые или нечитаемые): {failed}");
        }
        _ => {
            eprintln!("использование: dump <Data> | rewrite <Data>");
            std::process::exit(2);
        }
    }
}
