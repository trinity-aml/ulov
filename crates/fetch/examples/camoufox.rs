//! Живая проверка загрузки Camoufox: ищет установленный (PATH,
//! `~/.cache/camoufox`, кэш Ulov), иначе качает последний релиз
//! daijro/camoufox с GitHub и печатает путь.
//!
//! ```text
//! HOME=<каталог> XDG_CACHE_HOME=<каталог> cargo run -p ulov-fetch --example camoufox
//! ```
//!
//! Без `XDG_CACHE_HOME` кэш — `~/.cache/jacred/camoufox/`, тот же, что у
//! jacred-go. Архив — около 700 МБ.

use ulov_fetch::Camoufox;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_target(false).init();
    let fox = Camoufox::default();
    let started = std::time::Instant::now();
    match fox.ensure().await {
        Ok(p) => println!(
            "camoufox={} ({:.1} с)",
            p.display(),
            started.elapsed().as_secs_f64()
        ),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
