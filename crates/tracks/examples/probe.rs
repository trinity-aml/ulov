//! Живая проверка анализатора: дорожки одной раздачи.
//!
//! `cargo run -p ulov-tracks --example probe -- <ffprobe> <magnet> [no-dht | участники ip:порт]`
//! С участниками — только они и трекеры из magnet, без DHT; `no-dht` — только
//! трекеры.

use std::time::Instant;

use ulov_filedb::tracks::info_hash_from_magnet;
use ulov_tracks::Analyzer;
use ulov_tracks::torrent::{Options, TorrentAnalyzer};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,mtorrent=off,ulov_tracks=debug".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [ffprobe, magnet, peers @ ..] = &args[..] else {
        eprintln!("usage: probe <ffprobe> <magnet> [no-dht | ip:port ...]");
        std::process::exit(2);
    };
    let dht = peers.is_empty();
    let peers = peers.iter().filter(|p| *p != "no-dht");
    let peers: Vec<_> = peers.map(|p| p.parse().expect("ip:port")).collect();
    let analyzer = TorrentAnalyzer::new(
        ffprobe.into(),
        Options {
            dht: dht.then(|| std::env::temp_dir().join("ulov-probe")),
            local: !peers.is_empty(),
            peers,
            ..Default::default()
        },
    );
    let hash = info_hash_from_magnet(magnet).expect("btih");
    let start = Instant::now();
    let result = analyzer.analyze(&hash, std::slice::from_ref(magnet)).await;
    println!("{:.1} s", start.elapsed().as_secs_f64());
    match result {
        Ok(streams) => {
            for s in streams {
                println!("{}", s.to_json());
            }
        }
        Err(e) => println!("error: {e}"),
    }
}
