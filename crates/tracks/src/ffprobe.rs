//! Поиск и загрузка `ffprobe`. Порт `tracks/ffprobe_download.go` из jacred-go.
//!
//! По порядку: `ffprobe` в PATH, `<data>/bin/ffprobe` от прошлой загрузки,
//! затем статическая сборка johnvansickle.com для этой платформы — в
//! `<data>/bin/ffprobe`. Сначала качается `.md5`, потом архив; из архива берётся
//! первый обычный файл с именем `ffprobe`, в каком бы каталоге он ни лежал.
//!
//! Отличия от Go:
//! - `ffprobe` пишется во временный файл рядом (`.ffprobe-<pid>.<номер>.unpack`)
//!   и встаёт на место через `rename`, уже целый и с правом на запуск. Go пишет
//!   сразу в `<data>/bin/ffprobe`: если его убить посреди распаковки, следующий
//!   запуск примет обрывок за готовый;
//! - архив (41 МБ) — в файле без имени в том же каталоге, а не в памяти, и
//!   распаковывается потоком;
//! - если future бросили (остановка Ulov), распаковка в своём потоке
//!   прекращается, и следов не остаётся;
//! - путь возвращается абсолютный: у Go при `Data` он относительный;
//! - ссылка в никуда на месте `ffprobe` заменяется файлом. Go пишет сквозь неё,
//!   а если загрузка не удалась — удаляет ссылку;
//! - только Linux. Сборок для Windows (gyan.dev) и macOS (evermeet.cx, с
//!   проверкой подписи PGP) нет: там — ошибка Go для неизвестной платформы.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use lzma_rust2::XzReader;
use md5::{Digest, Md5};
use tokio::io::AsyncWriteExt;
use ulov_config::go_quote;
use ulov_fetch::{
    bytes_path, go_join, go_mkdir_all, go_path_error, look_path, path_bytes, sweep_dead_downloads,
};
use ulov_filedb::go_errno_text;
use ulov_filedb::gojson::go_lossy_utf8;
use ulov_filedb::gostr::to_lower;

/// Откуда качаются сборки.
pub const RELEASES_URL: &str = "https://johnvansickle.com/ffmpeg/releases";

/// На контрольную сумму и архив вместе.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Файл `.md5` читается не дальше этого.
const SUM_LIMIT: usize = 4096;
/// Начало файла xz: сигнатура и длина всего заголовка.
const XZ_MAGIC: &[u8] = b"\xfd7zXZ\0";
const XZ_HEADER_LEN: usize = 12;

/// `runtime.GOOS + "/" + runtime.GOARCH` по именам `std::env::consts`.
fn go_platform(os: &str, arch: &str) -> String {
    let os = if os == "macos" { "darwin" } else { os };
    let arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    format!("{os}/{arch}")
}

/// Платформа в имени архива johnvansickle.com (`ffprobeArtifacts`).
fn archive_arch(platform: &str) -> Option<&'static str> {
    match platform {
        "linux/amd64" => Some("amd64"),
        "linux/arm64" => Some("arm64"),
        "linux/arm" => Some("armhf"),
        "linux/386" => Some("i686"),
        _ => None,
    }
}

/// Поиск и загрузка `ffprobe`. Открытые поля подменяют тесты.
pub struct Ffprobe {
    /// Каталог сборок, без `/` в конце.
    pub base: String,
    /// Значение PATH.
    pub path_var: Option<OsString>,
    /// Платформа, как её называет Go: `linux/amd64`.
    pub platform: String,
    pub timeout: Duration,
    data_dir: PathBuf,
    http: wreq::Client,
}

impl Ffprobe {
    /// `data_dir` — каталог данных Ulov (`Data`).
    pub fn new(data_dir: impl Into<PathBuf>) -> Ffprobe {
        Ffprobe {
            base: RELEASES_URL.to_string(),
            path_var: std::env::var_os("PATH"),
            platform: go_platform(std::env::consts::OS, std::env::consts::ARCH),
            timeout: DOWNLOAD_TIMEOUT,
            data_dir: data_dir.into(),
            http: wreq::Client::builder()
                // `http.DefaultClient` идёт по редиректам (до 10).
                .redirect(wreq::redirect::Policy::limited(10))
                .build()
                .expect("клиент для загрузки ffprobe"),
        }
    }

    /// `EnsureFFprobe`: абсолютный путь к `ffprobe`; если его нет нигде — сборка
    /// для этой платформы качается в `<data>/bin`. Тексты ошибок — как у Go.
    pub async fn ensure(&self) -> Result<PathBuf, String> {
        if let Some(p) = look_path("ffprobe", self.path_var.as_deref()) {
            return Ok(p);
        }
        let bin_dir = go_join(&path_bytes(&self.data_dir), b"bin");
        let local = bytes_path(&go_join(
            &bin_dir,
            format!("ffprobe{}", std::env::consts::EXE_SUFFIX).as_bytes(),
        ));
        let ready = std::fs::metadata(&local).is_ok_and(|m| !m.is_dir());
        if !ready {
            self.install(&bin_dir, &local).await?;
        }
        std::path::absolute(&local).map_err(|e| go_path_error("abs", &local, &e))
    }

    async fn install(&self, bin_dir: &[u8], local: &Path) -> Result<(), String> {
        let platform = &self.platform;
        let Some(arch) = archive_arch(platform) else {
            return Err(format!(
                "ffprobe not found and auto-download is not supported on {platform} — please \
                 install ffmpeg/ffprobe manually (apt/brew/winget) and ensure ffprobe is in PATH"
            ));
        };
        let dir = bytes_path(bin_dir);
        go_mkdir_all(bin_dir, 0o755).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let url = format!("{}/ffmpeg-release-{arch}-static.tar.xz", self.base);
        tracing::info!(
            "tracks: ffprobe not found, downloading static build for {platform} from {url}"
        );
        if let Err(e) = self.download(&url, &dir, local).await {
            // `os.Remove`: пустой каталог на месте `ffprobe` мешал бы и дальше.
            let _ = std::fs::remove_dir(local);
            return Err(format!("download ffprobe: {e}"));
        }
        tracing::info!("tracks: ffprobe ready at {}", local.display());
        Ok(())
    }

    /// `downloadFFprobe`: сумма, архив, сверка, распаковка.
    async fn download(&self, url: &str, dir: &Path, local: &Path) -> Result<(), String> {
        /// Номер загрузки: после отмены новая может начаться раньше, чем
        /// остановится распаковка прежней.
        static SERIAL: AtomicU32 = AtomicU32::new(0);

        let deadline = Instant::now() + self.timeout;
        let sum_url = format!("{url}.md5");
        let expected = self
            .fetch_sum(&sum_url, deadline)
            .await
            .map_err(|e| format!("fetch checksum from {sum_url}: {e}"))?;

        sweep_dead_downloads(dir, "ffprobe");
        let tmp = dir.join(format!(
            ".ffprobe-{}.{}.unpack",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let (archive, actual) = self.fetch_archive(url, &tmp, deadline).await?;
        // Обе суммы — строчными: `fetch_sum` приводит её, как у Go.
        if actual != expected {
            return Err(format!(
                "md5 mismatch (got {actual}, expected {expected}) — archive may be corrupted, \
                 retry; if it persists please file an issue"
            ));
        }

        let guard = StopOnDrop::default();
        let (stop, local) = (guard.0.clone(), local.to_path_buf());
        tokio::task::spawn_blocking(move || extract(archive, &tmp, &local, stop))
            .await
            .map_err(|e| e.to_string())?
    }

    /// GET с заголовками Go-клиента; срок — на весь ответ, вместе с телом.
    async fn get(&self, url: &str, deadline: Instant) -> Result<wreq::Response, String> {
        self.http
            .get(url)
            .header("User-Agent", "Go-http-client/1.1")
            .header("Accept-Encoding", "gzip")
            .timeout(deadline.saturating_duration_since(Instant::now()))
            .send()
            .await
            .map_err(|e| e.to_string())
    }

    /// `fetchSidecarHex`: первое слово первой строки (`<сумма>  <имя файла>` или
    /// одна сумма), строчными.
    async fn fetch_sum(&self, url: &str, deadline: Instant) -> Result<String, String> {
        let resp = self.get(url, deadline).await?;
        if !resp.status().is_success() {
            return Err(format!("status {}", resp.status().as_u16()));
        }
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while body.len() < SUM_LIMIT
            && let Some(chunk) = stream.next().await
        {
            body.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
        }
        body.truncate(SUM_LIMIT);
        let text = go_lossy_utf8(&body);
        let line = text.split('\n').next().unwrap_or_default();
        let sum = to_lower(
            line.split_whitespace()
                .next()
                .ok_or("empty checksum file")?,
        );
        if !sum.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(format!("first token is not hex: {}", go_quote(&sum)));
        }
        Ok(sum)
    }

    /// `fetchAndHash`: архив и его MD5. Имя `tmp` убирается сразу после
    /// создания файла, так что от прерванной загрузки не остаётся ничего.
    async fn fetch_archive(
        &self,
        url: &str,
        tmp: &Path,
        deadline: Instant,
    ) -> Result<(File, String), String> {
        let resp = self.get(url, deadline).await?;
        if !resp.status().is_success() {
            return Err(format!("status {} from {url}", resp.status().as_u16()));
        }
        let file = create(tmp)?;
        std::fs::remove_file(tmp).map_err(|e| go_path_error("remove", tmp, &e))?;
        let mut file = tokio::fs::File::from_std(file);
        let mut md5 = Md5::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("read body: {e}"))?;
            md5.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| go_path_error("write", tmp, &e))?;
        }
        file.flush()
            .await
            .map_err(|e| go_path_error("write", tmp, &e))?;
        let sum = md5.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok((file.into_std().await, sum))
    }
}

/// Файл для записи и чтения; остаток прежнего с тем же именем стирается.
fn create(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| go_path_error("open", path, &e))
}

/// Поднимает флаг, когда future бросили (или она кончилась).
#[derive(Default)]
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Распакованный поток, чтение которого обрывается по флагу.
struct Stoppable<R> {
    src: R,
    stop: Arc<AtomicBool>,
}

impl<R: Read> Read for Stoppable<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("canceled"));
        }
        self.src.read(buf)
    }
}

/// Текст ошибки чтения или записи: обрыв данных — `io.ErrUnexpectedEOF` Go,
/// ошибка системы — как у `syscall.Errno`, остальное — от xz и tar.
fn io_error(e: io::Error) -> String {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        return "unexpected EOF".into();
    }
    go_errno_text(&e)
}

/// `extractFromTarXZ`: первый `ffprobe` архива — через `tmp` в `local`.
fn extract(
    mut archive: File,
    tmp: &Path,
    local: &Path,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    archive.rewind().map_err(io_error)?;
    let mut packed = BufReader::with_capacity(1 << 16, archive);
    // Заголовок Go читает сразу (`xz.NewReader`), и ошибка в нём — с приставкой
    // `xz: `; дальше ошибки xz приходят через tar.
    let header = packed.fill_buf().map_err(io_error)?;
    if header.len() < XZ_HEADER_LEN {
        return Err("xz: unexpected EOF".into());
    }
    if !header.starts_with(XZ_MAGIC) {
        return Err("xz: xz: invalid header magic bytes".into());
    }
    let mut tar = tar::Archive::new(Stoppable {
        src: XzReader::new(packed, true),
        stop,
    });
    let tar_error = |e| format!("tar: {}", io_error(e));
    for entry in tar.entries().map_err(tar_error)? {
        let mut entry = entry.map_err(tar_error)?;
        if !is_ffprobe(entry.header().as_bytes()[156], &entry.path_bytes()) {
            continue;
        }
        let size = entry.size();
        let result = write_binary(&mut entry, size, tmp, local);
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        return result;
    }
    Err("file \"ffprobe\" not found in archive".into())
}

/// `hdr.Typeflag == tar.TypeReg && path.Base(hdr.Name) == "ffprobe"`. Тип `\0`
/// (так писали до POSIX) — обычный файл, а с `/` в конце имени — каталог.
fn is_ffprobe(kind: u8, name: &[u8]) -> bool {
    let regular = kind == b'0' || (kind == 0 && !name.ends_with(b"/"));
    let base = name.rsplit(|&b| b == b'/').find(|part| !part.is_empty());
    regular && base == Some(b"ffprobe")
}

/// Файл пишется в `tmp` целиком, на диск, с правом на запуск — и только потом
/// встаёт на место `local`.
fn write_binary(src: &mut impl Read, size: u64, tmp: &Path, local: &Path) -> Result<(), String> {
    let mut out = create(tmp)?;
    // Конец архива посреди файла крейт tar не считает ошибкой.
    if io::copy(src, &mut out).map_err(io_error)? != size {
        return Err("unexpected EOF".into());
    }
    ulov_config::set_unix_mode(tmp, 0o755)
        .map_err(|e| format!("chmod ffprobe: {}", go_path_error("chmod", tmp, &e)))?;
    out.sync_all().map_err(|e| go_path_error("sync", tmp, &e))?;
    // Не вышло — на месте `local` каталог, и текст тот же, что у Go на `open`.
    std::fs::rename(tmp, local).map_err(|e| go_path_error("open", local, &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_are_named_like_go() {
        for (os, arch, want) in [
            ("linux", "x86_64", "linux/amd64"),
            ("linux", "aarch64", "linux/arm64"),
            ("linux", "arm", "linux/arm"),
            ("linux", "x86", "linux/386"),
            ("linux", "riscv64", "linux/riscv64"),
            ("macos", "aarch64", "darwin/arm64"),
            ("windows", "x86_64", "windows/amd64"),
        ] {
            assert_eq!(go_platform(os, arch), want);
        }
        assert_eq!(
            Ffprobe::new("").platform,
            go_platform(std::env::consts::OS, std::env::consts::ARCH)
        );
    }
}
