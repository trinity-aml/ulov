//! Снимок страницы трекера для фикстур: GET тем же `Fetcher`, что у парсера
//! (отпечаток Chrome, заголовки jacred-go, настройки трекера по умолчанию), тело — в файл.
//! Службы браузера нет: если домен ответит челленджем Cloudflare, запрос упадёт.
//!
//! `cargo run -p ulov-fetch --example get -- <трекер> <url> <файл>`

use std::sync::Arc;

use ulov_config::Config;
use ulov_fetch::{Fetcher, HttpFlare};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [tracker, url, out] = args.as_slice() else {
        eprintln!("usage: get <трекер> <url> <файл>");
        std::process::exit(2);
    };
    let cfg = Config::defaults();
    let Some(ts) = cfg.trackers.get(tracker).cloned() else {
        eprintln!("unknown tracker {tracker}");
        std::process::exit(2);
    };
    let dir = std::env::temp_dir().join(format!("ulov-get-{}", std::process::id()));
    let f = Fetcher::new(cfg, &dir, Arc::new(HttpFlare::new("http://127.0.0.1:1")));
    let res = f.get(url, &ts).await;
    let _ = std::fs::remove_dir_all(&dir);
    match res {
        Ok(r) => {
            std::fs::write(out, &r.body).expect("write");
            println!("HTTP {} {} bytes -> {out}", r.status, r.body.len());
            if !(200..300).contains(&r.status) {
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
