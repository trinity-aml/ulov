//! Исходящие запросы к трекерам — порт `core/fetcher.go`, `core/tlsclient.go`,
//! `core/sessionstore.go`, `core/cf_auto.go`, `core/proxy.go`,
//! `core/cloakbrowser_pin.go`, `core/chrome_pin.go` и `core/camoufox_pin.go` из jacred-go. Браузер (flaresolverr-go) —
//! дочерний процесс за HTTP API `/v1` (`FlareProcess`).

mod camoufox;
mod cfauto;
mod chromepin;
mod client;
mod cloak;
mod cookies;
mod cp1251;
mod error;
mod fetcher;
pub mod flare;
mod flareproc;
mod headers;
mod lookpath;
mod plain;
mod proxy;
mod sessions;
mod unzip;

pub use camoufox::Camoufox;
pub use cfauto::CfAuto;
pub use chromepin::{ChromePin, sweep_dead_downloads};
pub use client::FetchResult;
pub use cloak::CloakBrowser;
pub use cookies::{caller_has_clearance, cookie_names, merge_cookies, strip_cf_managed};
pub use cp1251::decode_cp1251;
pub use error::{FetchError, go_duration};
pub use fetcher::{
    BrowserLogin, FetchOptions, Fetcher, SHARED_SESSION, extract_domain, is_cloudflare_challenge,
    looks_like_binary_download, origin_url,
};
pub use flare::{FlareBackend, HttpFlare};
pub use flareproc::{BINARY_ENV, BrowserDownloads, FlareProcess, find_binary};
pub use headers::{DEFAULT_USER_AGENT, same_page, sec_fetch_site};
pub use lookpath::look_path;
pub use plain::{PlainResponse, plain_get};
pub use proxy::{FetchProfile, pick_proxy};
pub use sessions::{FlareSession, SessionStore, domain_from_host};
// Пути и ошибки Go — ещё и для загрузки `ffprobe` (`ulov-tracks`).
pub use unzip::{bytes_path, go_join, go_mkdir_all, go_path_error, path_bytes};
