//! Закрепление версии Chrome for Testing (`flaresolverr_go.chrome_version`).
//! Порт `core/chrome_pin.go` из jacred-go.
//!
//! Версия — мажорная («146», полная берётся из `LATEST_RELEASE_146`) или
//! полная («146.0.7103.92», три точки и больше). Браузер и chromedriver этой
//! версии качаются архивами с `storage.googleapis.com` в
//! `~/.cache/jacred/chrome-for-testing/<версия>/` — тот же каталог, что у
//! jacred-go, так что установка, скачанная Go-версией, подхватывается.
//!
//! Отличия от Go:
//! - архив распаковывается во временный каталог и переносится целиком
//!   (`unzip_staged`): прерванная или неудачная распаковка не оставляет
//!   браузер, который следующий запуск принял бы за готовый;
//! - временный архив — в каталоге кэша, а не в системном временном (там часто
//!   tmpfs), и на загрузку — 30 минут, как у CloakBrowser, а не 5: у Go
//!   медленная загрузка не кончается никогда и повторяется при каждом запуске.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::unzip::{
    bytes_path, chmod, go_join, go_mkdir_all, go_path_error, path_bytes, unzip_staged,
};

/// Откуда качаются архивы.
pub const CFT_BASE_URL: &str = "https://storage.googleapis.com/chrome-for-testing-public";
/// Полная версия по мажорной: к адресу дописывается номер.
pub const CFT_LATEST_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/LATEST_RELEASE_";

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Ответ `LATEST_RELEASE_<N>` читается не дальше этого.
const RESOLVE_LIMIT: usize = 128;

/// Каталог платформы у Chrome for Testing (`cftPlatform`); пусто — платформа
/// не поддерживается. `os`/`arch` — как в `std::env::consts`.
pub(crate) fn platform_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("linux", "x86_64") => "linux64",
        ("macos", "aarch64") => "mac-arm64",
        ("macos", "x86_64") => "mac-x64",
        ("windows", "x86_64") => "win64",
        ("windows", "x86") => "win32",
        _ => "",
    }
}

/// `pinnedBinaryPaths`: где лежат браузер и chromedriver после распаковки.
pub(crate) fn binary_paths(install: &Path, platform: &str, os: &str) -> (PathBuf, PathBuf) {
    let (chrome, driver) = match os {
        "macos" => (
            "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chromedriver",
        ),
        "windows" => ("chrome.exe", "chromedriver.exe"),
        _ => ("chrome", "chromedriver"),
    };
    (
        install.join(format!("chrome-{platform}")).join(chrome),
        install
            .join(format!("chromedriver-{platform}"))
            .join(driver),
    )
}

/// `os.UserCacheDir()` + `jacred/chrome-for-testing`; без него —
/// `<temp>/jacred-cache/jacred/chrome-for-testing`, как в jacred-go.
pub fn default_cache_dir() -> PathBuf {
    let base =
        crate::cloak::user_cache_dir().unwrap_or_else(|| std::env::temp_dir().join("jacred-cache"));
    base.join("jacred").join("chrome-for-testing")
}

/// `fileExists`: есть и не каталог (ссылка — по тому, куда ведёт).
fn file_exists(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| !m.is_dir())
}

/// Загрузка и кэш Chrome for Testing.
#[derive(Clone)]
pub struct ChromePin {
    latest: String,
    base: String,
    dir: PathBuf,
    pub(crate) platform: &'static str,
    pub(crate) os: &'static str,
    http: wreq::Client,
}

impl Default for ChromePin {
    fn default() -> Self {
        ChromePin::new(CFT_LATEST_URL, CFT_BASE_URL, default_cache_dir())
    }
}

impl ChromePin {
    /// `latest` — адрес `LATEST_RELEASE_` без номера, `base` — корень архивов,
    /// `dir` — корень кэша.
    pub fn new(latest: &str, base: &str, dir: PathBuf) -> ChromePin {
        ChromePin {
            latest: latest.to_string(),
            base: base.to_string(),
            dir,
            platform: platform_for(std::env::consts::OS, std::env::consts::ARCH),
            os: std::env::consts::OS,
            http: wreq::Client::builder()
                // `http.DefaultClient` идёт по редиректам (до 10).
                .redirect(wreq::redirect::Policy::limited(10))
                .build()
                .expect("клиент для загрузки Chrome for Testing"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `EnsureChromeVersion`: пути к браузеру и к chromedriver этой версии;
    /// недостающий из них качается. Тексты ошибок — как у Go.
    pub async fn ensure(&self, version: &str) -> Result<(PathBuf, PathBuf), String> {
        let version = version.trim();
        if version.is_empty() {
            return Err("chrome_version is empty".into());
        }
        if self.platform.is_empty() {
            return Err(format!(
                "chrome_version: unsupported platform {}/{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ));
        }
        let full = self.resolve(version).await?;
        // `filepath.Join`: версия с `/` или `..` чистится, как у Go.
        let install = bytes_path(&go_join(&path_bytes(&self.dir), full.as_bytes()));
        let (chrome, driver) = binary_paths(&install, self.platform, self.os);
        let (chrome_ok, driver_ok) = (file_exists(&chrome), file_exists(&driver));
        if chrome_ok && driver_ok {
            return Ok((chrome, driver));
        }
        go_mkdir_all(&path_bytes(&install), 0o755)
            .map_err(|e| format!("chrome_version: mkdir cache: {e}"))?;
        let platform = self.platform;
        for (ok, what, bin, label) in [
            (chrome_ok, "chrome", &chrome, "chrome binary"),
            (driver_ok, "chromedriver", &driver, "chromedriver"),
        ] {
            if ok {
                continue;
            }
            let url = format!("{}/{full}/{platform}/{what}-{platform}.zip", self.base);
            self.download_and_extract(&url, &install, what)
                .await
                .map_err(|e| format!("chrome_version: download {what}: {e}"))?;
            if !file_exists(bin) {
                return Err(format!(
                    "chrome_version: {label} not found after extract at {}",
                    bin.display()
                ));
            }
            chmod(bin, 0o755);
        }
        Ok((chrome, driver))
    }

    /// `resolveChromeFullVersion`: полная версия (три точки и больше) — как
    /// есть, иначе `LATEST_RELEASE_<мажорная>`.
    pub(crate) async fn resolve(&self, version: &str) -> Result<String, String> {
        if version.matches('.').count() >= 3 {
            return Ok(version.to_string());
        }
        let major = version.split('.').next().unwrap_or_default();
        let resp = self
            .http
            .get(format!("{}{major}", self.latest))
            .timeout(RESOLVE_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("resolve Chrome version: {e}"))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(format!(
                "resolve Chrome version: unexpected status {status} for major {major}"
            ));
        }
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while body.len() < RESOLVE_LIMIT {
            match stream.next().await {
                Some(chunk) => body.extend_from_slice(&chunk.map_err(|e| e.to_string())?),
                None => break,
            }
        }
        body.truncate(RESOLVE_LIMIT);
        let full = String::from_utf8_lossy(&body).trim().to_string();
        if full.is_empty() {
            return Err(format!(
                "resolve Chrome version: empty response for major {major}"
            ));
        }
        Ok(full)
    }

    /// `downloadAndExtract`: только ответ 200; архив — во временный файл в
    /// каталоге установки, распаковка — через `unzip_staged`. В именах —
    /// pid: два процесса с одним кэшем друг другу не мешают.
    async fn download_and_extract(&self, url: &str, dest: &Path, what: &str) -> Result<(), String> {
        sweep_dead_downloads(dest, what);
        let label = format!("{what}-{}", std::process::id());
        let part = dest.join(format!(".{label}.zip.download"));
        let result = download_file(&self.http, url, &part, DOWNLOAD_TIMEOUT).await;
        let result = match result {
            Ok(()) => {
                let (part2, dest2) = (part.clone(), dest.to_path_buf());
                let stage = dest.join(format!(".{label}.unzip"));
                tokio::task::spawn_blocking(move || unzip_staged(&part2, &dest2, &stage))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r)
            }
            Err(e) => Err(e),
        };
        let _ = tokio::fs::remove_file(&part).await;
        result
    }
}

/// Остатки загрузок умерших процессов (`.<что>-<pid>.zip.download` и
/// `.<что>-<pid>.unzip`, у `ffprobe` — `.<что>-<pid>.<номер>.unpack`): Ulov
/// убили посреди загрузки. Весят они десятки и сотни мегабайт, а лежат не в
/// системном временном каталоге, который чистит перезагрузка. Живых процессов
/// (и свои) не трогаются.
pub fn sweep_dead_downloads(dir: &Path, what: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix('.'))
            .and_then(|n| n.strip_prefix(what))
            .and_then(|n| n.strip_prefix('-'))
            .and_then(|n| n.split_once('.'))
            .filter(|(_, rest)| {
                matches!(*rest, "zip.download" | "unzip") || rest.ends_with(".unpack")
            })
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if crate::flareproc::alive(pid) {
            continue;
        }
        let p = e.path();
        let removed = if e.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        if removed.is_ok() {
            tracing::info!("{what}: removed a leftover download {}", p.display());
        }
    }
}

/// GET в файл: годен только ответ 200 (иначе `download <url>: status N`, как
/// у Go), тело пишется в `path` по мере прихода.
pub(crate) async fn download_file(
    http: &wreq::Client,
    url: &str,
    path: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let resp = http
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("download {url}: status {status}"));
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| go_path_error("open", path, &e))?;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        file.write_all(&chunk)
            .await
            .map_err(|e| go_path_error("write", path, &e))?;
    }
    file.flush()
        .await
        .map_err(|e| go_path_error("write", path, &e))
}

#[cfg(test)]
#[path = "chromepin_tests.rs"]
pub(crate) mod tests;
