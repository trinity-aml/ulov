//! Файловые операции, общие для бакетов, индекса и резервных копий.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use ulov_config::UnixMode;

/// `os.MkdirAll(dir, 0o755)`: каталоги создаются с правами 0755 (до umask), как у Go.
pub(crate) fn create_dir_all(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .unix_mode(0o755)
        .create(dir)
}

/// `path` + `suffix` без преобразования в строку.
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s: OsString = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Заменяет файл атомарно: пишет `<path><suffix>`, делает fsync и переименовывает
/// поверх `path`. При любой ошибке временный файл удаляется, а старый остаётся
/// целым. Без fsync переименование может попасть на диск раньше данных, и после
/// отключения питания на месте файла окажется пустой.
pub(crate) fn write_atomic(
    path: &Path,
    suffix: &str,
    fill: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_dir_all(dir)?;
    }
    let tmp = with_suffix(path, suffix);
    let result = (|| {
        let file = File::create(&tmp)?;
        let mut w = BufWriter::new(&file);
        fill(&mut w)?;
        w.flush()?;
        drop(w);
        file.sync_all()
    })()
    .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Копирует `src` в `dst` через `<dst>.partial` → fsync → rename (`copyFileAtomic`):
/// резервная копия, обрезанная падением посреди копирования, хуже отсутствующей.
pub(crate) fn copy_file_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    let mut input = File::open(src)?;
    write_atomic(dst, ".partial", |w| io::copy(&mut input, w).map(drop))
}

/// Все файлы под `root` в лексическом порядке, как `filepath.Walk`. Символические
/// ссылки не раскрываются: ссылка на каталог считается файлом. Ошибка чтения
/// каталога прерывает обход (`walk_errors = Fail`) или пропускается (`Skip`).
pub(crate) fn walk_files(
    root: &Path,
    on_error: WalkErrors,
    visit: &mut dyn FnMut(&Path),
) -> io::Result<()> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) => return on_error.handle(e),
    };
    if !meta.is_dir() {
        visit(root);
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = match fs::read_dir(root) {
        Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(e) => return on_error.handle(e),
    };
    entries.sort();
    for entry in entries {
        walk_files(&entry, on_error, visit)?;
    }
    Ok(())
}

/// Что делать с ошибкой чтения при обходе каталога.
#[derive(Clone, Copy)]
pub(crate) enum WalkErrors {
    /// Вернуть ошибку и прекратить обход.
    Fail,
    /// Пропустить недоступное и продолжить.
    Skip,
}

impl WalkErrors {
    fn handle(self, e: io::Error) -> io::Result<()> {
        match self {
            WalkErrors::Fail => Err(e),
            WalkErrors::Skip => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Порт `TestAFailedWriteLeavesThePreviousBucketIntact`: запись, упавшая на
    /// середине, не трогает прежний файл и убирает временный.
    #[test]
    fn a_failed_write_leaves_the_previous_file_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ab").join("bucket");
        write_atomic(&path, ".tmp", |w| w.write_all(b"good")).unwrap();
        let err = write_atomic(&path, ".tmp", |w| {
            w.write_all(b"half of the new con")?;
            Err(io::Error::other("encoder failed"))
        });
        assert!(err.is_err());
        assert_eq!(
            fs::read(&path).unwrap(),
            b"good",
            "прежнее содержимое потеряно"
        );
        assert!(
            !with_suffix(&path, ".tmp").exists(),
            "временный файл не убран"
        );
    }

    /// Запись заменяет файл, а не пишет в него: у нового содержимого другой inode.
    #[cfg(unix)]
    #[test]
    fn write_replaces_the_inode() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        write_atomic(&path, ".tmp", |w| w.write_all(b"1")).unwrap();
        let before = fs::metadata(&path).unwrap().ino();
        write_atomic(&path, ".tmp", |w| w.write_all(b"2")).unwrap();
        assert_ne!(fs::metadata(&path).unwrap().ino(), before);
    }
}
