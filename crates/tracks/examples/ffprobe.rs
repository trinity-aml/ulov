//! Живая проверка загрузки ffprobe: ищет его в PATH и в `<каталог>/bin`, иначе
//! качает сборку johnvansickle.com (41 МБ) и печатает путь.
//!
//! ```text
//! PATH= target/release/examples/ffprobe <каталог данных>
//! ```
//!
//! С обычным PATH найдётся системный ffprobe, если он есть.

use ulov_tracks::ffprobe::Ffprobe;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_target(false).init();
    let Some(dir) = std::env::args_os().nth(1) else {
        eprintln!("usage: ffprobe <каталог данных>");
        std::process::exit(2);
    };
    let started = std::time::Instant::now();
    match Ffprobe::new(dir).ensure().await {
        Ok(p) => println!(
            "ffprobe={} ({:.1} с)",
            p.display(),
            started.elapsed().as_secs_f64()
        ),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
