//! CloakBrowser — Chromium с патчами отпечатка (github.com/CloakHQ/CloakBrowser).
//! Порт `core/cloakbrowser_pin.go` из jacred-go.
//!
//! По заметкам jacred-go, это единственный браузер, который проходит
//! управляемый челлендж Cloudflare на rutracker: Camoufox и обычный Chrome
//! получают интерактивный виджет Turnstile и зацикливаются на нём.
//!
//! Бесплатна только линия v146: у v148+ (Pro) в релизах лишь контрольные
//! суммы. Поэтому префикс тега закреплён, а не берётся `/releases/latest`;
//! суффикс `-pro` отсекается отдельно — на случай, если платный релиз когда-то
//! выложит файлы.
//!
//! Кэш — тот же каталог, что у jacred-go (`~/.cache/jacred/cloakbrowser/<тег>/`),
//! так что установка, скачанная Go-версией, подхватывается без загрузки.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use ulov_config::UnixMode;

use crate::unzip::unzip;

pub const RELEASES_API: &str =
    "https://api.github.com/repos/CloakHQ/CloakBrowser/releases?per_page=30";
const FREE_TAG: &str = "chromium-v146.";
const PRO_SUFFIX: &str = "-pro";
const SUMS_ASSET: &str = "SHA256SUMS";
const USER_AGENT: &str = "ulov";
const API_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Архив релиза для этой платформы и префикс тега, которым ограничен выбор
/// (пустой — любой бесплатный релиз). `os`/`arch` — как в
/// `std::env::consts`.
pub(crate) fn asset_for(os: &str, arch: &str) -> (&'static str, &'static str) {
    match (os, arch) {
        ("linux", "x86_64") => ("cloakbrowser-linux-x64.tar.gz", FREE_TAG),
        ("linux", "aarch64") => ("cloakbrowser-linux-arm64.tar.gz", FREE_TAG),
        // macOS-сборок после v145 нет, и закреплённый v146 исключил бы
        // платформу совсем; берётся новейший бесплатный релиз, где файл есть.
        ("macos", "aarch64") => ("cloakbrowser-darwin-arm64.tar.gz", ""),
        ("macos", "x86_64") => ("cloakbrowser-darwin-x64.tar.gz", ""),
        ("windows", "x86_64") => ("cloakbrowser-windows-x64.zip", FREE_TAG),
        _ => ("", ""),
    }
}

fn binary_names() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("chrome.exe", "chromedriver.exe")
    } else {
        ("chrome", "chromedriver")
    }
}

/// `os.UserCacheDir()` из Go + `jacred/cloakbrowser`; если его нет —
/// `<temp>/jacred-cache/jacred/cloakbrowser`, как в jacred-go.
pub fn default_cache_dir() -> PathBuf {
    let base = user_cache_dir().unwrap_or_else(|| std::env::temp_dir().join("jacred-cache"));
    base.join("jacred").join("cloakbrowser")
}

pub(crate) fn user_cache_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    if cfg!(target_os = "macos") {
        return env("HOME").map(|h| PathBuf::from(h).join("Library/Caches"));
    }
    if cfg!(windows) {
        return env("LocalAppData").map(PathBuf::from);
    }
    match env("XDG_CACHE_HOME") {
        // Go отвергает относительный путь в XDG_CACHE_HOME.
        Some(dir) => Some(PathBuf::from(dir)).filter(|p| p.is_absolute()),
        None => env("HOME").map(|h| PathBuf::from(h).join(".cache")),
    }
}

/// Один найденный релиз: архив и файл контрольных сумм рядом с ним.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub asset_name: String,
    pub asset_url: String,
    /// Пусто, если релиз не публикует SHA256SUMS.
    pub sums_url: String,
    pub tag: String,
    pub size_mb: u64,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Поиск, загрузка и кэш CloakBrowser.
#[derive(Clone)]
pub struct CloakBrowser {
    api: String,
    dir: PathBuf,
    asset: (&'static str, &'static str),
    http: wreq::Client,
}

impl Default for CloakBrowser {
    fn default() -> Self {
        CloakBrowser::new(RELEASES_API, default_cache_dir())
    }
}

impl CloakBrowser {
    /// `api` — список релизов GitHub, `dir` — корень кэша.
    pub fn new(api: &str, dir: PathBuf) -> CloakBrowser {
        CloakBrowser {
            api: api.to_string(),
            dir,
            asset: asset_for(std::env::consts::OS, std::env::consts::ARCH),
            http: wreq::Client::builder()
                // GitHub отдаёт файлы релиза редиректом; у wreq по умолчанию
                // редиректы выключены.
                .redirect(wreq::redirect::Policy::limited(10))
                .build()
                .expect("клиент для загрузки CloakBrowser"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `EnsureCloakBrowser`: пути к браузеру и к chromedriver из того же
    /// архива (их мажорные версии совпадают по построению). Если кэш не
    /// содержит именно новейший бесплатный тег, качается он (~207 МБ, ~700 МБ
    /// распакованным), а прежние установки удаляются.
    ///
    /// Сначала выясняется тег, потом смотрится кэш: иначе первая скачанная
    /// версия осталась бы навсегда. Недоступность GitHub или битая загрузка —
    /// не повод терять рабочую установку: тогда берётся новейшая из кэша.
    pub async fn ensure(&self) -> Result<(PathBuf, PathBuf), String> {
        let (asset, prefix) = self.asset;
        if asset.is_empty() {
            return Err(format!(
                "cloakbrowser: unsupported platform {}/{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ));
        }
        let fallback = |err: String| match newest_local(&self.dir) {
            Some((b, d, tag)) => {
                tracing::warn!("cloakbrowser: {err} — falling back to cached {tag}");
                Ok((b, d))
            }
            None => Err(err),
        };
        let rel = match self.resolve(asset, prefix).await {
            Ok(r) => r,
            Err(e) => return fallback(e),
        };
        if let Some((b, d)) = find_in_tag(&self.dir, &rel.tag) {
            return Ok((b, d));
        }
        if let Err(e) = tokio::fs::create_dir_all(&self.dir).await {
            return Err(format!("cloakbrowser: mkdir {}: {e}", self.dir.display()));
        }
        let dest = self.dir.join(&rel.tag);
        tracing::info!(
            "cloakbrowser: downloading {} {} (~{} MB) to {}",
            rel.tag,
            asset,
            rel.size_mb,
            dest.display()
        );
        if let Err(e) = self.download_and_extract(&rel, &dest).await {
            return fallback(format!("cloakbrowser: {e}"));
        }
        let (b, d) = find_in_tag(&self.dir, &rel.tag).ok_or_else(|| {
            let (bn, dn) = binary_names();
            format!(
                "cloakbrowser: {bn:?}/{dn:?} not found under {} after extract",
                dest.display()
            )
        })?;
        set_executable(&b);
        set_executable(&d);
        prune(&self.dir, &rel.tag);
        tracing::info!(
            "cloakbrowser: ready {} browser={} driver={}",
            rel.tag,
            b.display(),
            d.display()
        );
        Ok((b, d))
    }

    /// Список релизов — от новых к старым; берётся первый бесплатный, в
    /// котором есть файл для этой платформы (не у каждого тега есть все).
    pub(crate) async fn resolve(&self, asset: &str, prefix: &str) -> Result<Release, String> {
        let resp = self
            .http
            .get(&self.api)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", USER_AGENT)
            .timeout(API_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("cloakbrowser: query github api: {e}"))?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("cloakbrowser: query github api: {e}"))?;
        if status != 200 {
            let head = String::from_utf8_lossy(&body[..body.len().min(512)])
                .trim()
                .to_string();
            return Err(format!("cloakbrowser: github api status {status}: {head}"));
        }
        let releases: Vec<ApiRelease> = serde_json::from_slice(&body)
            .map_err(|e| format!("cloakbrowser: decode releases: {e}"))?;
        for r in releases {
            if !r.tag_name.starts_with(prefix) || r.tag_name.ends_with(PRO_SUFFIX) {
                continue;
            }
            let mut out = Release {
                asset_name: asset.to_string(),
                asset_url: String::new(),
                sums_url: String::new(),
                tag: r.tag_name.clone(),
                size_mb: 0,
            };
            for a in r.assets {
                if a.name == asset {
                    out.asset_url = a.browser_download_url;
                    out.size_mb = a.size / (1024 * 1024);
                } else if a.name == SUMS_ASSET {
                    out.sums_url = a.browser_download_url;
                }
            }
            if !out.asset_url.is_empty() {
                return Ok(out);
            }
        }
        let scope = if prefix.is_empty() {
            "any free".to_string()
        } else {
            format!("{prefix}*")
        };
        Err(format!("cloakbrowser: no {asset} asset in {scope} release"))
    }

    /// Ожидаемая SHA-256 из SHA256SUMS релиза: строка `version=…`, затем
    /// строки `<hex>  <имя>`.
    pub(crate) async fn fetch_sum(&self, url: &str, asset: &str) -> Result<String, String> {
        let resp = self
            .http
            .get(url)
            .header("User-Agent", USER_AGENT)
            .timeout(API_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().as_u16() != 200 {
            return Err(format!("status {}", resp.status().as_u16()));
        }
        let body = resp.bytes().await.map_err(|e| e.to_string())?;
        let body = String::from_utf8_lossy(&body[..body.len().min(64 << 10)]).into_owned();
        for line in body.split('\n') {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() == 2 && f[1] == asset {
                return Ok(f[0].to_string());
            }
        }
        Err(format!("no entry for {asset}"))
    }

    /// Архив качается во временный файл, сверяется с SHA256SUMS релиза и
    /// распаковывается в соседний `<тег>.tmp`, который затем переименовывается:
    /// прерванная загрузка не оставит установку, которую `find_in_tag` примет.
    ///
    /// Сумма приходит с того же GitHub, так что от взломанного издателя она не
    /// защищает — она ловит обрезанную или битую загрузку до того, как ~700 МБ
    /// распакуются и запустятся. Релиз без SHA256SUMS — предупреждение;
    /// несовпавшая сумма — ошибка.
    ///
    /// Отличие от Go: временный архив лежит в каталоге кэша, а не в системном
    /// временном (там часто tmpfs, то есть 200 МБ оперативной памяти).
    async fn download_and_extract(&self, rel: &Release, dest: &Path) -> Result<(), String> {
        let part = self.dir.join(format!(".{}.download", rel.tag));
        let result = self.download_to(rel, &part).await;
        let result = match result {
            Ok(()) => self.verify(rel, &part).await,
            Err(e) => Err(e),
        };
        let result = match result {
            Ok(()) => {
                let (part2, dest2) = (part.clone(), dest.to_path_buf());
                let zip = rel.asset_url.ends_with(".zip");
                tokio::task::spawn_blocking(move || install(&part2, &dest2, zip))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()))
            }
            Err(e) => Err(e),
        };
        let _ = tokio::fs::remove_file(&part).await;
        result
    }

    async fn download_to(&self, rel: &Release, path: &Path) -> Result<(), String> {
        let resp = self
            .http
            .get(&rel.asset_url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().as_u16() != 200 {
            return Err(format!(
                "download {}: status {}",
                rel.asset_url,
                resp.status().as_u16()
            ));
        }
        let mut file = tokio::fs::File::create(path)
            .await
            .map_err(|e| e.to_string())?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
        file.flush().await.map_err(|e| e.to_string())
    }

    async fn verify(&self, rel: &Release, path: &Path) -> Result<(), String> {
        if rel.sums_url.is_empty() {
            tracing::warn!(
                "cloakbrowser: release {} publishes no {SUMS_ASSET} — archive not verified",
                rel.tag
            );
            return Ok(());
        }
        let want = match self.fetch_sum(&rel.sums_url, &rel.asset_name).await {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(
                    "cloakbrowser: could not read {SUMS_ASSET} for {} ({e}) — archive not verified",
                    rel.asset_name
                );
                return Ok(());
            }
        };
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || verify_sha256(&path, &want))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("verify {}: {e}", rel.asset_name))?;
        tracing::info!("cloakbrowser: sha256 verified for {}", rel.asset_name);
        Ok(())
    }
}

fn set_executable(path: &Path) {
    let _ = ulov_config::set_unix_mode(path, 0o755);
}

pub(crate) fn verify_sha256(path: &Path, want: &str) -> Result<(), String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    io::copy(&mut f, &mut h).map_err(|e| e.to_string())?;
    let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !got.eq_ignore_ascii_case(want) {
        return Err(format!("sha256 mismatch: got {got}, want {want}"));
    }
    Ok(())
}

/// Распаковка в `<dest>.tmp` и переименование в `dest`.
fn install(archive: &Path, dest: &Path, zip: bool) -> io::Result<()> {
    let stage = PathBuf::from(format!("{}.tmp", dest.display()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)?;
    // Сборка для Windows — в zip.
    let unpacked = if zip {
        unzip(archive, &stage).map_err(io::Error::other)
    } else {
        untar_gz(archive, &stage)
    };
    if let Err(e) = unpacked {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(dest);
    std::fs::rename(&stage, dest)
}

/// Распаковка `.tar.gz` с отказом от записей, выходящих за `dest`. Ссылки
/// сохраняются — сборка Chromium на них опирается.
///
/// Сверх Go: запись не может идти *сквозь* уже распакованную ссылку
/// (`a -> /etc`, затем `a/passwd`): в Go такая запись проходила проверку
/// префикса и писала за пределы каталога. В архиве CloakBrowser ссылки только
/// на файлы, так что настоящую установку это не затрагивает.
pub(crate) fn untar_gz(src: &Path, dest: &Path) -> io::Result<()> {
    let file = std::fs::File::open(src)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        let rel = clean_relative(&name);
        if rel.as_os_str().is_empty() {
            return Err(io::Error::other(format!(
                "tar entry escapes destination: {}",
                name.display()
            )));
        }
        let target = dest.join(&rel);
        through_no_symlink(dest, &rel)?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if kind.is_symlink() {
            let link = entry
                .link_name()?
                .ok_or_else(|| {
                    io::Error::other(format!("symlink without target: {}", name.display()))
                })?
                .into_owned();
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = std::fs::remove_file(&target);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&link, &target)?;
            #[cfg(not(unix))]
            let _ = link;
        } else if kind.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
            let mut out = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .unix_mode(mode)
                .open(&target)?;
            io::copy(&mut entry, &mut out)?;
        }
    }
    Ok(())
}

/// `filepath.Clean("/" + name)` без ведущего `/`: `..` не поднимается выше
/// корня. Пустой результат — запись указывает на сам каталог.
fn clean_relative(name: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in name.components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

fn through_no_symlink(dest: &Path, rel: &Path) -> io::Result<()> {
    let mut at = dest.to_path_buf();
    let parts: Vec<_> = rel.components().collect();
    for c in &parts[..parts.len().saturating_sub(1)] {
        at.push(c);
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(io::Error::other(format!(
                "tar entry passes through a symlink: {}",
                rel.display()
            )));
        }
    }
    Ok(())
}

/// Готовая установка одного тега: должны быть оба файла, иначе
/// недораспакованная установка сошла бы за рабочую.
pub(crate) fn find_in_tag(dir: &Path, tag: &str) -> Option<(PathBuf, PathBuf)> {
    let root = dir.join(tag);
    if !root.is_dir() {
        return None;
    }
    let (bn, dn) = binary_names();
    let (mut browser, mut driver) = (None, None);
    walk(&root, &mut |path| {
        match path.file_name().and_then(|n| n.to_str()) {
            Some(n) if n == bn => browser = Some(path.to_path_buf()),
            Some(n) if n == dn => driver = Some(path.to_path_buf()),
            _ => {}
        }
        browser.is_some() && driver.is_some()
    });
    Some((browser?, driver?))
}

/// Обход как `filepath.Walk`: по алфавиту, в ссылки на каталоги не заходит.
/// `visit` возвращает `true`, чтобы остановиться.
fn walk(dir: &Path, visit: &mut dyn FnMut(&Path) -> bool) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if walk(&path, visit) {
                return true;
            }
        } else if visit(&path) {
            return true;
        }
    }
    false
}

/// Новейшая по времени изменения полная установка — на случай, когда список
/// релизов недоступен. Не по имени: точечные версии не сортируются как
/// строки (…177.10 встала бы раньше …177.5).
pub(crate) fn newest_local(dir: &Path) -> Option<(PathBuf, PathBuf, String)> {
    let mut best: Option<(std::time::SystemTime, PathBuf, PathBuf, String)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !e.file_type().is_ok_and(|t| t.is_dir()) || name.ends_with(".tmp") {
            continue;
        }
        let Some((b, d)) = find_in_tag(dir, &name) else {
            continue;
        };
        let Ok(mtime) = e.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(t, ..)| mtime > *t) {
            best = Some((mtime, b, d, name));
        }
    }
    best.map(|(_, b, d, tag)| (b, d, tag))
}

/// Удаляет все установки, кроме только что сделанной: каждая ~700 МБ.
pub(crate) fn prune(dir: &Path, keep: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !e.file_type().is_ok_and(|t| t.is_dir()) || name == keep {
            continue;
        }
        if std::fs::remove_dir_all(e.path()).is_ok() {
            tracing::info!("cloakbrowser: removed superseded install {name}");
        }
    }
}

#[cfg(test)]
#[path = "cloak_tests.rs"]
mod tests;
