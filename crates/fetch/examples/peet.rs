//! Какие заголовки и какой отпечаток видит сервер от сборщика: GET с кукой и
//! POST формы с Referer, Origin и нестандартными заголовками.
//!
//! Без аргументов — через https://tls.peet.ws/api/all (HTTP/2, нужна сеть),
//! печатает JA4, отпечаток HTTP/2 и кадр HEADERS. С адресом — шлёт туда и
//! печатает тело ответа как есть: так, через эхо-сервер, сверяется HTTP/1.1.
//! Куки фиктивные. Сравнивать с тем же замером Go-клиента jacred-go
//! (`core.Fetcher.Do`).
//!
//! `cargo run -p ulov-fetch --example peet [-- http://127.0.0.1:port/]`

use std::sync::Arc;

use ulov_config::{Config, TrackerSettings};
use ulov_fetch::{FetchOptions, Fetcher, HttpFlare};

const PEET: &str = "https://tls.peet.ws/api/all";

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let url = std::env::args().nth(1).unwrap_or_else(|| PEET.to_string());
    let origin = ulov_fetch::origin_url(&url)
        .trim_end_matches('/')
        .to_string();
    let dir = std::env::temp_dir().join(format!("ulov-peet-{}", std::process::id()));
    let f = Fetcher::new(
        Config::defaults(),
        &dir,
        Arc::new(HttpFlare::new("http://127.0.0.1:1")),
    );
    let get = FetchOptions {
        extra_cookie: "sid=1; cf_clearance=x".into(),
        ..FetchOptions::default()
    };
    let post = FetchOptions {
        method: "POST".into(),
        body: b"login=1".to_vec(),
        content_type: "application/x-www-form-urlencoded".into(),
        extra_cookie: "sid=1".into(),
        extra_headers: vec![
            ("Referer".into(), format!("{origin}/login")),
            ("Origin".into(), origin.clone()),
            ("X-Requested-With".into(), "XMLHttpRequest".into()),
            ("x-csrf-token".into(), "t".into()),
            ("Zz".into(), "1".into()),
        ],
        ..FetchOptions::default()
    };
    let cases = if url == PEET {
        vec![get.clone(), get, post]
    } else {
        vec![get, post]
    };
    for opts in cases {
        let res = f
            .request(&url, &TrackerSettings::default(), opts)
            .await
            .expect("запрос");
        if url != PEET {
            println!("{}\n--", res.text());
            continue;
        }
        let d: serde_json::Value = serde_json::from_slice(&res.body).expect("JSON tls.peet.ws");
        println!("ja4 {}", d["tls"]["ja4"].as_str().unwrap_or("?"));
        println!(
            "h2 {}",
            d["http2"]["akamai_fingerprint"].as_str().unwrap_or("?")
        );
        for frame in d["http2"]["sent_frames"].as_array().into_iter().flatten() {
            if frame["frame_type"] == "HEADERS" {
                for h in frame["headers"].as_array().into_iter().flatten() {
                    println!("  {}", h.as_str().unwrap_or("?"));
                }
            }
        }
        println!("--");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
