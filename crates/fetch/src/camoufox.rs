//! Camoufox для `browser_backend: geckodriver` без `browser_path`. Порт
//! `core/camoufox_pin.go` из jacred-go.
//!
//! Сначала ищется уже установленный браузер (`FindCamoufoxBinary`):
//! `camoufox` в PATH, `~/.cache/camoufox/camoufox` (и `camoufox-bin`) —
//! раскладка самого daijro/camoufox, затем кэш Ulov
//! `~/.cache/jacred/camoufox/` (обход каталога по алфавиту, как
//! `filepath.Walk`). Если нет нигде, последний релиз daijro/camoufox с
//! GitHub для этой платформы качается в кэш Ulov — тот же, что у jacred-go.
//!
//! Отличия от Go:
//! - **браузер под новым именем `camoucat`.** С 2026-12-13 (v159.0-beta.45)
//!   daijro/camoufox выпускает его как camoucat: архив
//!   `camoucat-…-lin.x86_64.zip`, бинарник `camoucat` (тот же Gecko, с
//!   `application.ini`). Go ищет только `camoufox`, и с последним релизом
//!   каждый запуск качает 1,3 ГБ и падает. Здесь, если Go-шный поиск ничего не
//!   нашёл, в кэше Ulov ищется и `camoucat` — тем же обходом, и после
//!   распаковки тоже. Всё, что находит Go, находится так же;
//! - архив распаковывается во временный каталог рядом с кэшем и переносится
//!   целиком (`unzip_staged`). У Go распаковка идёт прямо в кэш, и если она
//!   оборвалась после `camoufox`, следующий запуск находит его обходом и
//!   берёт недораспакованный браузер;
//! - временный архив — рядом с кэшем, а не в системном временном каталоге
//!   (там часто tmpfs, а архив camoucat — 1,3 ГБ). Остатки загрузок
//!   умерших процессов убираются перед следующей загрузкой
//!   (`sweep_dead_downloads`).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use ulov_filedb::go_decode_struct;
use ulov_filedb::gojson::{decode_first, go_lossy_utf8};

use crate::chromepin::{download_file, sweep_dead_downloads};
use crate::lookpath::look_path;
use crate::unzip::{bytes_path, chmod, go_clean, go_join, go_mkdir_all, path_bytes, unzip_staged};

/// Последний релиз daijro/camoufox.
pub const CAMOUFOX_LATEST_API: &str =
    "https://api.github.com/repos/daijro/camoufox/releases/latest";

const API_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Сколько тела ответа API с ошибкой попадает в её текст.
const API_ERROR_BODY: usize = 512;

/// Хвост имени архива daijro/camoufox для платформы (`camoufoxAssetSuffix`);
/// пусто — платформа не поддерживается. `os`/`arch` — как в
/// `std::env::consts`.
pub(crate) fn asset_suffix(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("linux", "x86_64") => "lin.x86_64.zip",
        ("linux", "aarch64") => "lin.arm64.zip",
        ("linux", "x86") => "lin.i686.zip",
        ("macos", "aarch64") => "mac.arm64.zip",
        ("macos", "x86_64") => "mac.x86_64.zip",
        ("windows", "x86_64") => "win.x86_64.zip",
        ("windows", "x86") => "win.i686.zip",
        _ => "",
    }
}

/// `camoufoxBinaryName`.
pub(crate) fn binary_name(os: &str) -> &'static str {
    if os == "windows" {
        "camoufox.exe"
    } else {
        "camoufox"
    }
}

/// Новое имя того же браузера (релизы с v159.0-beta.45).
pub(crate) fn new_binary_name(os: &str) -> &'static str {
    if os == "windows" {
        "camoucat.exe"
    } else {
        "camoucat"
    }
}

/// `os.UserCacheDir()` + `jacred/camoufox`; без него —
/// `<temp>/jacred-cache/jacred/camoufox`, как в jacred-go.
pub fn default_cache_dir() -> PathBuf {
    let base =
        crate::cloak::user_cache_dir().unwrap_or_else(|| std::env::temp_dir().join("jacred-cache"));
    base.join("jacred").join("camoufox")
}

/// `findCamoufoxInDir`: обход как у `filepath.Walk` — сам каталог, затем
/// элементы по алфавиту байтов, вглубь; ссылки не раскрываются. Первый не
/// каталог с именем `name` (это может быть и сам `root`, и ссылка).
/// Нечитаемое пропускается.
pub(crate) fn find_in_dir(root: &Path, name: &str) -> Option<PathBuf> {
    fn walk(p: &Path, name: &OsStr) -> Option<PathBuf> {
        let meta = std::fs::symlink_metadata(p).ok()?;
        if !meta.is_dir() {
            return (p.file_name() == Some(name)).then(|| p.to_path_buf());
        }
        let mut names: Vec<OsString> = std::fs::read_dir(p)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        names.sort_by(|a, b| a.as_encoded_bytes().cmp(b.as_encoded_bytes()));
        names.iter().find_map(|n| walk(&p.join(n), name))
    }
    walk(root, OsStr::new(name))
}

/// `filepath.Base` для строки журнала.
fn go_base(s: &str) -> &str {
    let t = s.trim_end_matches('/');
    if t.is_empty() {
        return if s.is_empty() { "." } else { "/" };
    }
    t.rsplit('/').next().unwrap_or(t)
}

#[derive(Default)]
struct Asset {
    name: String,
    url: String,
    size: i64,
}

#[derive(Default)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

go_decode_struct!(Asset, "a release asset", {
    "name" => name,
    "browser_download_url" => url,
    "size" => size,
});
go_decode_struct!(Release, "a release", {
    "tag_name" => tag_name,
    "assets" => assets,
});

/// Поиск, загрузка и кэш Camoufox.
#[derive(Clone)]
pub struct Camoufox {
    api: String,
    dir: PathBuf,
    path_var: Option<OsString>,
    home: Option<PathBuf>,
    pub(crate) suffix: &'static str,
    pub(crate) bin: &'static str,
    /// `camoucat`: ищется, только когда `bin` нет нигде.
    pub(crate) new_bin: &'static str,
    http: wreq::Client,
}

impl Default for Camoufox {
    /// Как у Go: PATH и HOME процесса, кэш — `os.UserCacheDir()`.
    fn default() -> Self {
        Camoufox::new(
            CAMOUFOX_LATEST_API,
            default_cache_dir(),
            std::env::var_os("PATH"),
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from),
        )
    }
}

impl Camoufox {
    /// `api` — адрес последнего релиза, `dir` — кэш Ulov
    /// (`…/jacred/camoufox`), `path_var` — значение PATH, `home` — домашний
    /// каталог (`None` — его нет, как у Go при пустом `HOME`).
    pub fn new(
        api: &str,
        dir: PathBuf,
        path_var: Option<OsString>,
        home: Option<PathBuf>,
    ) -> Camoufox {
        Camoufox {
            api: api.to_string(),
            // `filepath.Join` в `camoufoxCacheDir` чистит путь.
            dir: bytes_path(&go_clean(&path_bytes(&dir))),
            path_var,
            home,
            suffix: asset_suffix(std::env::consts::OS, std::env::consts::ARCH),
            bin: binary_name(std::env::consts::OS),
            new_bin: new_binary_name(std::env::consts::OS),
            http: wreq::Client::builder()
                // `http.DefaultClient` идёт по редиректам (до 10).
                .redirect(wreq::redirect::Policy::limited(10))
                .build()
                .expect("клиент для загрузки Camoufox"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `FindCamoufoxBinary`, затем `camoucat` в кэше Ulov: установленный
    /// браузер или `None`.
    pub fn find(&self) -> Option<PathBuf> {
        self.find_go()
            .or_else(|| find_in_dir(&self.dir, self.new_bin))
    }

    /// Поиск как у Go: только `camoufox`.
    fn find_go(&self) -> Option<PathBuf> {
        if let Some(p) = look_path("camoufox", self.path_var.as_deref()) {
            return Some(p);
        }
        if let Some(home) = &self.home {
            for rel in [".cache/camoufox/camoufox", ".cache/camoufox/camoufox-bin"] {
                let p = bytes_path(&go_join(&path_bytes(home), rel.as_bytes()));
                if std::fs::metadata(&p).is_ok_and(|m| !m.is_dir()) {
                    return Some(p);
                }
            }
        }
        find_in_dir(&self.dir, self.bin)
    }

    /// `EnsureCamoufox`: путь к браузеру; если его нет нигде — последний
    /// релиз для этой платформы в кэш Ulov. Тексты ошибок — как у Go.
    pub async fn ensure(&self) -> Result<PathBuf, String> {
        if let Some(p) = self.find() {
            return Ok(p);
        }
        if self.suffix.is_empty() {
            return Err(format!(
                "camoufox: unsupported platform {}/{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ));
        }
        go_mkdir_all(&path_bytes(&self.dir), 0o755)
            .map_err(|e| format!("camoufox: mkdir {}: {e}", self.dir.display()))?;
        let (url, size_mb) = self.resolve().await?;
        tracing::info!(
            "camoufox: downloading {} (~{size_mb} MB) to {}",
            go_base(&url),
            self.dir.display()
        );
        self.download_and_extract(&url)
            .await
            .map_err(|e| format!("camoufox: {e}"))?;
        let found =
            find_in_dir(&self.dir, self.bin).or_else(|| find_in_dir(&self.dir, self.new_bin));
        let Some(bin) = found else {
            return Err(format!(
                "camoufox: binary {:?} not found under {} after extract",
                self.bin,
                self.dir.display()
            ));
        };
        chmod(&bin, 0o755);
        tracing::info!("camoufox: ready at {}", bin.display());
        Ok(bin)
    }

    /// `resolveCamoufoxAsset`: адрес и размер (МиБ) первого архива релиза,
    /// имя которого кончается на хвост платформы.
    async fn resolve(&self) -> Result<(String, i64), String> {
        let resp = self
            .http
            .get(&self.api)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "jacred-go")
            .timeout(API_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("camoufox: query github api: {e}"))?;
        let status = resp.status().as_u16();
        if status != 200 {
            // `io.ReadAll(io.LimitReader(body, 512))`, ошибка чтения не важна.
            let mut body = Vec::new();
            let mut stream = resp.bytes_stream();
            while body.len() < API_ERROR_BODY {
                match stream.next().await {
                    Some(Ok(chunk)) => body.extend_from_slice(&chunk),
                    _ => break,
                }
            }
            body.truncate(API_ERROR_BODY);
            return Err(format!(
                "camoufox: github api status {status}: {}",
                go_lossy_utf8(&body).trim()
            ));
        }
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("camoufox: decode release: {e}"))?;
        // `json.NewDecoder(body).Decode`: первое значение, хвост не читается.
        let release: Release =
            decode_first(&body).map_err(|e| format!("camoufox: decode release: {e}"))?;
        release
            .assets
            .iter()
            .find(|a| a.name.ends_with(self.suffix))
            .map(|a| (a.url.clone(), a.size / (1024 * 1024)))
            .ok_or_else(|| {
                format!(
                    "camoufox: no asset with suffix {:?} in release {}",
                    self.suffix, release.tag_name
                )
            })
    }

    /// `downloadAndExtractCamoufox`: архив и временный каталог — рядом с
    /// кэшем, не внутри: обход кэша не должен найти недораспакованное. В
    /// именах — pid: два процесса с одним кэшем друг другу не мешают.
    async fn download_and_extract(&self, url: &str) -> Result<(), String> {
        let parent = self.dir.parent().unwrap_or(&self.dir).to_path_buf();
        sweep_dead_downloads(&parent, "camoufox");
        let label = format!("camoufox-{}", std::process::id());
        let part = parent.join(format!(".{label}.zip.download"));
        let stage = parent.join(format!(".{label}.unzip"));
        let result = match download_file(&self.http, url, &part, DOWNLOAD_TIMEOUT).await {
            Ok(()) => {
                let (part2, dest) = (part.clone(), self.dir.clone());
                tokio::task::spawn_blocking(move || unzip_staged(&part2, &dest, &stage))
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

#[cfg(test)]
#[path = "camoufox_tests.rs"]
mod tests;
