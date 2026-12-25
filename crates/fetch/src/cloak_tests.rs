//! Порт `core/cloakbrowser_pin_test.go`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use axum::routing::get;
use sha2::{Digest, Sha256};

use super::*;

/// Форма настоящего ответа GitHub, только нужные теги, от новых к старым.
const RELEASES: &str = r#"[
 {"tag_name":"chromium-v150.0.7871.114.4-pro","assets":[
   {"name":"SHA256SUMS","browser_download_url":"https://x/150/SHA256SUMS","size":100}]},
 {"tag_name":"chromium-v148.0.7778.215.5-pro","assets":[
   {"name":"SHA256SUMS","browser_download_url":"https://x/148/SHA256SUMS","size":100}]},
 {"tag_name":"chromium-v146.0.7680.177.5","assets":[
   {"name":"cloakbrowser-linux-x64.tar.gz","browser_download_url":"https://x/146.5/linux-x64","size":216890134},
   {"name":"cloakbrowser-windows-x64.zip","browser_download_url":"https://x/146.5/win-x64","size":562000000},
   {"name":"SHA256SUMS","browser_download_url":"https://x/146.5/SHA256SUMS","size":100}]},
 {"tag_name":"chromium-v146.0.7680.177.4","assets":[
   {"name":"cloakbrowser-linux-arm64.tar.gz","browser_download_url":"https://x/146.4/linux-arm64","size":200000000},
   {"name":"cloakbrowser-linux-x64.tar.gz","browser_download_url":"https://x/146.4/linux-x64","size":216000000},
   {"name":"SHA256SUMS","browser_download_url":"https://x/146.4/SHA256SUMS","size":100}]},
 {"tag_name":"chromium-v145.0.7632.109.2","assets":[
   {"name":"cloakbrowser-darwin-arm64.tar.gz","browser_download_url":"https://x/145/darwin-arm64","size":190000000},
   {"name":"cloakbrowser-darwin-x64.tar.gz","browser_download_url":"https://x/145/darwin-x64","size":195000000},
   {"name":"SHA256SUMS","browser_download_url":"https://x/145/SHA256SUMS","size":100}]},
 {"tag_name":"chromium-v142.0.7444.175","assets":[
   {"name":"cloakbrowser-darwin-arm64.tar.gz","browser_download_url":"https://x/142/darwin-arm64","size":180000000}]}
]"#;

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn releases_api() -> String {
    serve(axum::Router::new().fallback(|| async { RELEASES })).await
}

/// Архив в форме настоящего: chrome и chromedriver в корне и ссылка.
fn fake_archive() -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tw = tar::Builder::new(gz);
    for name in ["chrome", "chromedriver"] {
        let body = format!("#!/bin/false\n{name}");
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o755);
        h.set_entry_type(tar::EntryType::Regular);
        tw.append_data(&mut h, name, body.as_bytes()).unwrap();
    }
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_mode(0o777);
    h.set_size(0);
    tw.append_link(&mut h, "libEGL.so", "chrome").unwrap();
    tw.into_inner().unwrap().finish().unwrap()
}

fn hex_sha256(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// Список релизов, чьи ссылки ведут на тот же сервер: `ensure` проходит
/// целиком — выбор, загрузка, сверка, распаковка, чистка. `corrupt` — архив
/// не совпадает с опубликованной суммой.
async fn download_server(tag: &'static str, corrupt: bool) -> (String, Arc<AtomicUsize>) {
    let archive = fake_archive();
    let sum = hex_sha256(&archive);
    let (asset, _) = asset_for(std::env::consts::OS, std::env::consts::ARCH);
    let served = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let list = format!(
        r#"[{{"tag_name":"{tag}","assets":[
            {{"name":"{asset}","browser_download_url":"{base}/dl/{asset}","size":{}}},
            {{"name":"SHA256SUMS","browser_download_url":"{base}/dl/SHA256SUMS","size":100}}]}}]"#,
        archive.len()
    );
    let sums = format!("version={tag}\n{sum}  {asset}\n");
    let counter = served.clone();
    let app = axum::Router::new()
        .route("/releases", get(move || async move { list }))
        .route("/dl/SHA256SUMS", get(move || async move { sums }))
        .route(
            &format!("/dl/{asset}"),
            get(move || {
                let counter = counter.clone();
                let mut body = archive.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    if corrupt {
                        body.extend_from_slice(b"tampered");
                    }
                    body
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("{base}/releases"), served)
}

/// Готовая (или недораспакованная) установка.
fn install_tag(root: &Path, tag: &str, complete: bool) {
    let dir = root.join(tag);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("chrome"), "x").unwrap();
    if complete {
        std::fs::write(dir.join("chromedriver"), "x").unwrap();
    }
}

/// Имена файлов — апстримные: macOS публикуется как «darwin».
#[test]
fn asset_names_per_platform() {
    for (os, arch, asset, prefix) in [
        ("linux", "x86_64", "cloakbrowser-linux-x64.tar.gz", FREE_TAG),
        (
            "linux",
            "aarch64",
            "cloakbrowser-linux-arm64.tar.gz",
            FREE_TAG,
        ),
        (
            "windows",
            "x86_64",
            "cloakbrowser-windows-x64.zip",
            FREE_TAG,
        ),
        ("macos", "aarch64", "cloakbrowser-darwin-arm64.tar.gz", ""),
        ("macos", "x86_64", "cloakbrowser-darwin-x64.tar.gz", ""),
        ("freebsd", "x86_64", "", ""),
        ("windows", "aarch64", "", ""),
    ] {
        assert_eq!(asset_for(os, arch), (asset, prefix), "{os}/{arch}");
    }
}

#[tokio::test]
async fn resolve_picks_the_newest_free_release_that_has_the_asset() {
    let cb = CloakBrowser::new(&releases_api().await, PathBuf::from("/nonexistent"));
    let (a, p) = asset_for("linux", "x86_64");
    let rel = cb.resolve(a, p).await.unwrap();
    assert_eq!(rel.tag, "chromium-v146.0.7680.177.5");
    assert_eq!(rel.sums_url, "https://x/146.5/SHA256SUMS");
    assert_eq!(rel.size_mb, 206);

    // У новейшего тега нет arm64 — обход идёт дальше.
    let (a, p) = asset_for("linux", "aarch64");
    assert_eq!(
        cb.resolve(a, p).await.unwrap().tag,
        "chromium-v146.0.7680.177.4"
    );

    // macOS без закрепления доходит до линии v145.
    for arch in ["aarch64", "x86_64"] {
        let (a, p) = asset_for("macos", arch);
        assert_eq!(
            cb.resolve(a, p).await.unwrap().tag,
            "chromium-v145.0.7632.109.2"
        );
    }

    // Pro-теги отсекаются по суффиксу, независимо от префикса.
    let rel = cb.resolve("SHA256SUMS", "").await.unwrap();
    assert_eq!(rel.tag, "chromium-v146.0.7680.177.5");

    assert!(
        cb.resolve("cloakbrowser-plan9-x64.tar.gz", "")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn fetch_sum_reads_only_checksum_rows() {
    let body = "version=146.0.7680.177.5\n\
        4a12bcde95fa1bb1beef2b41ab5e5c27c36be78e3be3d0dac8c64d705216670e  cloakbrowser-linux-x64.tar.gz\n\
        b213795cb32c3169f766c74ce1d0275fc89d3df256de39c04da7fb4c23b7fdbe  cloakbrowser-windows-x64.zip\n";
    let url = serve(axum::Router::new().fallback(move || async move { body })).await;
    let cb = CloakBrowser::new("http://127.0.0.1:1", PathBuf::new());
    assert_eq!(
        cb.fetch_sum(&url, "cloakbrowser-linux-x64.tar.gz")
            .await
            .unwrap(),
        "4a12bcde95fa1bb1beef2b41ab5e5c27c36be78e3be3d0dac8c64d705216670e"
    );
    assert!(
        cb.fetch_sum(&url, "146.0.7680.177.5").await.is_err(),
        "строка version= — не сумма"
    );
    assert!(
        cb.fetch_sum(&url, "cloakbrowser-darwin-x64.tar.gz")
            .await
            .is_err()
    );
}

#[test]
fn sha256_is_compared_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("blob");
    std::fs::write(&p, "cloakbrowser archive contents").unwrap();
    let sum = hex_sha256(b"cloakbrowser archive contents");
    assert!(verify_sha256(&p, &sum).is_ok());
    assert!(verify_sha256(&p, &sum.to_uppercase()).is_ok());
    assert!(verify_sha256(&p, &"0".repeat(64)).is_err());
}

#[test]
fn find_in_tag_needs_both_binaries() {
    let root = tempfile::tempdir().unwrap();
    install_tag(root.path(), "chromium-v146.0.7680.177.5", true);
    install_tag(root.path(), "chromium-v146.0.7680.177.4", false);
    let (b, d) = find_in_tag(root.path(), "chromium-v146.0.7680.177.5").unwrap();
    assert!(b.to_string_lossy().contains("177.5") && d.ends_with("chromedriver"));
    assert!(find_in_tag(root.path(), "chromium-v146.0.7680.177.4").is_none());
    assert!(find_in_tag(root.path(), "chromium-v999").is_none());
}

/// По времени изменения, а не по имени: .10 новее .5.
#[test]
fn newest_local_is_by_mtime() {
    let root = tempfile::tempdir().unwrap();
    install_tag(root.path(), "chromium-v146.0.7680.177.10", true);
    install_tag(root.path(), "chromium-v146.0.7680.177.5", true);
    let old = std::fs::File::open(root.path().join("chromium-v146.0.7680.177.5")).unwrap();
    old.set_modified(SystemTime::now() - Duration::from_secs(7200))
        .unwrap();
    let (b, d, tag) = newest_local(root.path()).unwrap();
    assert_eq!(tag, "chromium-v146.0.7680.177.10");
    assert!(b.exists() && d.exists());
    assert!(newest_local(&root.path().join("nope")).is_none());
}

/// Установка нужного тега в кэше — без загрузки: так при каждом запуске.
#[tokio::test]
async fn a_cached_tag_is_served_without_downloading() {
    const TAG: &str = "chromium-v146.0.7680.177.5";
    let (api, served) = download_server(TAG, false).await;
    let root = tempfile::tempdir().unwrap();
    install_tag(root.path(), TAG, true);
    let (b, d) = CloakBrowser::new(&api, root.path().into())
        .ensure()
        .await
        .unwrap();
    assert!(b.to_string_lossy().contains(TAG) && d.to_string_lossy().contains(TAG));
    assert_eq!(served.load(Ordering::SeqCst), 0);
}

/// Старый тег в кэше не заменяет более новый: качается новый, старый удаляется,
/// ссылки в сборке остаются ссылками.
#[tokio::test]
async fn a_newer_tag_is_downloaded_and_the_old_one_pruned() {
    const NEW: &str = "chromium-v146.0.7680.177.5";
    const OLD: &str = "chromium-v146.0.7680.177.1";
    let (api, served) = download_server(NEW, false).await;
    let root = tempfile::tempdir().unwrap();
    install_tag(root.path(), OLD, true);
    let (b, d) = CloakBrowser::new(&api, root.path().into())
        .ensure()
        .await
        .unwrap();
    assert!(b.to_string_lossy().contains(NEW) && d.to_string_lossy().contains(NEW));
    assert_eq!(served.load(Ordering::SeqCst), 1);
    let link = std::fs::symlink_metadata(root.path().join(NEW).join("libEGL.so")).unwrap();
    assert!(link.file_type().is_symlink(), "ссылка превратилась в файл");
    assert!(
        !root.path().join(OLD).exists(),
        "прежняя установка осталась"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&b).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
    let leftovers: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, [NEW], "временные файлы загрузки остались");
}

/// Несовпавшая сумма: установка не появляется, рабочая из кэша остаётся;
/// без кэша — ошибка с причиной.
#[tokio::test]
async fn a_corrupt_archive_is_rejected() {
    const NEW: &str = "chromium-v146.0.7680.177.5";
    const OLD: &str = "chromium-v146.0.7680.177.1";
    let (api, _) = download_server(NEW, true).await;
    let root = tempfile::tempdir().unwrap();
    install_tag(root.path(), OLD, true);
    let (b, _) = CloakBrowser::new(&api, root.path().into())
        .ensure()
        .await
        .unwrap();
    assert!(b.to_string_lossy().contains(OLD));
    assert!(!root.path().join(NEW).exists());

    let empty = tempfile::tempdir().unwrap();
    let err = CloakBrowser::new(&api, empty.path().into())
        .ensure()
        .await
        .unwrap_err();
    assert!(err.contains("sha256 mismatch"), "{err}");
    assert!(!empty.path().join(NEW).exists());
}

/// GitHub недоступен — рабочая установка из кэша; без кэша — ошибка, а не
/// пустые пути.
#[tokio::test]
async fn falls_back_to_the_cache_when_the_api_is_down() {
    let api = serve(axum::Router::new().fallback(|| async {
        (
            axum::http::StatusCode::FORBIDDEN,
            r#"{"message":"API rate limit exceeded"}"#,
        )
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    install_tag(root.path(), "chromium-v146.0.7680.177.5", true);
    assert!(
        CloakBrowser::new(&api, root.path().into())
            .ensure()
            .await
            .is_ok()
    );
    let empty = tempfile::tempdir().unwrap();
    let err = CloakBrowser::new(&api, empty.path().into())
        .ensure()
        .await
        .unwrap_err();
    assert!(err.contains("github api status 403"), "{err}");
}

#[test]
fn prune_keeps_only_the_given_tag() {
    let root = tempfile::tempdir().unwrap();
    install_tag(root.path(), "chromium-v146.0.7680.177.5", true);
    install_tag(root.path(), "chromium-v146.0.7680.177.4", true);
    prune(root.path(), "chromium-v146.0.7680.177.5");
    assert!(root.path().join("chromium-v146.0.7680.177.5").exists());
    assert!(!root.path().join("chromium-v146.0.7680.177.4").exists());
}

/// Запись сквозь распакованную ссылку отвергается (в Go она проходила).
#[test]
fn untar_refuses_to_write_through_a_symlink() {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tw = tar::Builder::new(gz);
    let outside = tempfile::tempdir().unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_size(0);
    tw.append_link(&mut h, "a", outside.path()).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_size(4);
    h.set_mode(0o644);
    tw.append_data(&mut h, "a/evil", &b"evil"[..]).unwrap();
    let bytes = tw.into_inner().unwrap().finish().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("x.tar.gz");
    std::fs::write(&archive, bytes).unwrap();
    let dest = dir.path().join("out");
    std::fs::create_dir_all(&dest).unwrap();
    let err = untar_gz(&archive, &dest).unwrap_err();
    assert!(err.to_string().contains("through a symlink"), "{err}");
    assert!(!outside.path().join("evil").exists());
}

#[test]
fn clean_relative_like_go_clean() {
    for (name, want) in [
        ("chrome", "chrome"),
        ("./a/b", "a/b"),
        ("../../etc/passwd", "etc/passwd"),
        ("a/../../b", "b"),
        ("/abs/x", "abs/x"),
        ("./", ""),
    ] {
        assert_eq!(
            clean_relative(Path::new(name)),
            PathBuf::from(want),
            "{name}"
        );
    }
}
