//! Живая проверка `FlareProcess` на настоящих flaresolverr-go и браузере:
//! холодные запросы подряд (по умолчанию два), пересоздание службы, снова
//! холодный. «Холодный» — без сессии и без кук: каждый раз новый браузер.
//!
//! ```text
//! ULOV_FLARESOLVERR=<путь к flaresolverr-go или flaresolverr-rust> \
//!   cargo run -p ulov-fetch --example flare -- <url> [backend] [headless] [запросов]
//! ```
//!
//! По умолчанию `cloakbrowser` с окном (Xvfb поднимется сам, если нет
//! `DISPLAY`). Рабочий каталог службы — во временном каталоге. Печатаются
//! только имена кук.

use std::time::{Duration, Instant};

use ulov_config::FlareSolverrGoConfig;
use ulov_fetch::flare::{V1Request, V1Response};
use ulov_fetch::{FlareBackend, FlareProcess};

const MARKERS: [&str; 4] = [
    "Just a moment",
    "challenge-platform",
    "cf_chl_opt",
    "Один момент",
];

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_target(false).init();
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("адрес страницы");
    let cfg = FlareSolverrGoConfig {
        browser_backend: args.next().unwrap_or_else(|| "cloakbrowser".into()),
        headless: Some(args.next().is_some_and(|h| h == "true")),
        ..FlareSolverrGoConfig::default()
    };
    let cold: usize = args
        .next()
        .map_or(2, |n| n.parse().expect("число запросов"));
    let data = std::env::temp_dir().join(format!("ulov-flare-{}", std::process::id()));
    let p = FlareProcess::new(&cfg, &data);
    p.prepare();

    let get = || V1Request {
        cmd: "request.get".into(),
        url: url.clone(),
        max_timeout: 90_000,
        ..V1Request::default()
    };
    let report = |label: &str, t: Instant, r: &V1Response| {
        let sol = r.solution.clone().unwrap_or_default();
        let mut names: Vec<_> = sol.cookies.iter().map(|c| c.name.clone()).collect();
        names.sort();
        println!(
            "{label}: {:.1}s status={} http={} cookies={names:?} challenge_in_body={} body={} message={:?}",
            t.elapsed().as_secs_f64(),
            r.status,
            sol.status,
            MARKERS.iter().any(|m| sol.response.contains(m)),
            sol.response.len(),
            r.message
        );
    };
    let timeout = Duration::from_secs(150);
    for i in 1..=cold {
        let t = Instant::now();
        let r = p.request(get(), timeout).await;
        report(&format!("{i} cold"), t, &r);
    }
    let t = Instant::now();
    println!(
        "recycle: {} in {:.1}s",
        p.recycle("live check").await,
        t.elapsed().as_secs_f64()
    );
    let t = Instant::now();
    let r = p.request(get(), timeout).await;
    report(&format!("{} cold after recycle", cold + 1), t, &r);
    p.close().await;
    let _ = std::fs::remove_dir_all(&data);
}
