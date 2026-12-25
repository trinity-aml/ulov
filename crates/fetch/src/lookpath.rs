//! `exec.LookPath` Go: поиск программы в PATH. Им ищутся Camoufox и `ffprobe`.

use std::ffi::OsStr;
use std::path::PathBuf;

#[cfg(unix)]
use crate::unzip::{bytes_path, go_join};

/// `findExecutable`: есть (по ссылке), не каталог и можно запустить —
/// `faccessat(X_OK, AT_EACCESS)`, а где его нет — по битам `x`.
#[cfg(unix)]
fn find_executable(p: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if meta.is_dir() {
        return false;
    }
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: строка с нулём на конце живёт до конца вызова.
    let rc = unsafe { libc::faccessat(libc::AT_FDCWD, c.as_ptr(), libc::X_OK, libc::AT_EACCESS) };
    if rc == 0 {
        return true;
    }
    let errno = std::io::Error::last_os_error().raw_os_error();
    if errno == Some(libc::ENOSYS) || errno == Some(libc::EPERM) {
        use std::os::unix::fs::PermissionsExt;
        return meta.permissions().mode() & 0o111 != 0;
    }
    false
}

/// `exec.LookPath(file)` для имени без `/`: каталоги PATH по порядку (пустой —
/// `.`), первый запускаемый. Найденный по относительному пути — ошибка
/// `ErrDot`, и поиск на этом кончается.
#[cfg(unix)]
pub fn look_path(file: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let path = path.map(OsStr::as_bytes).unwrap_or_default();
    // `filepath.SplitList("")` — ни одного каталога.
    if path.is_empty() {
        return None;
    }
    for dir in path.split(|&b| b == b':') {
        let dir: &[u8] = if dir.is_empty() { b"." } else { dir };
        let p = bytes_path(&go_join(dir, file.as_bytes()));
        if find_executable(&p) {
            return p.is_absolute().then_some(p);
        }
    }
    None
}

/// То же на Windows: `<file>.exe` в каталогах PATH.
#[cfg(not(unix))]
pub fn look_path(file: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .map(|d| d.join(format!("{file}{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| p.is_file())
        .filter(|p| p.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Права на запуск — по `faccessat`: без `x` у владельца файл не годится, даже
    /// если `x` есть у остальных.
    #[test]
    fn executable_by_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("camoufox");
        std::fs::write(&p, "x").unwrap();
        let set =
            |m: u32| std::fs::set_permissions(&p, std::fs::Permissions::from_mode(m)).unwrap();
        set(0o644);
        assert!(!find_executable(&p));
        set(0o611);
        // root запускает всё, у чего есть хоть один `x`.
        let root = unsafe { libc::geteuid() } == 0;
        assert_eq!(find_executable(&p), root);
        set(0o700);
        assert!(find_executable(&p));
        assert!(!find_executable(dir.path()));
        let path = std::ffi::OsString::from(format!("{}:/nonexistent", dir.path().display()));
        assert_eq!(look_path("camoufox", Some(&path)), Some(p));
        assert_eq!(look_path("camoufox", Some(std::ffi::OsStr::new(""))), None);
        assert_eq!(look_path("camoufox", None), None);
    }
}
