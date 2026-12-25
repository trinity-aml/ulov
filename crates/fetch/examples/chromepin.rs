//! Живая проверка закрепления Chrome for Testing (`chrome_version`): качает
//! браузер и chromedriver этой версии с googlechromelabs.github.io и
//! storage.googleapis.com и печатает пути.
//!
//! ```text
//! XDG_CACHE_HOME=<каталог> cargo run -p ulov-fetch --example chromepin -- <версия>
//! ```
//!
//! Кэш — `$XDG_CACHE_HOME/jacred/chrome-for-testing/<версия>/`, без
//! `XDG_CACHE_HOME` — `~/.cache/...`, тот же, что у jacred-go.

use ulov_fetch::ChromePin;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_target(false).init();
    let version = std::env::args().nth(1).unwrap_or_default();
    let pin = ChromePin::default();
    let started = std::time::Instant::now();
    match pin.ensure(&version).await {
        Ok((b, d)) => println!(
            "chrome={} driver={} ({:.1} с)",
            b.display(),
            d.display(),
            started.elapsed().as_secs_f64()
        ),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
