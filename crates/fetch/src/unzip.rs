//! `unzip` из `core/chrome_pin.go` jacred-go вместе с той частью
//! `archive/zip` Go, на которую он опирается: поиск конца каталога (и архив
//! с данными перед ним), ZIP64, методы stored и deflate, проверка размера и
//! CRC-32 (и по дескриптору данных), права записи (`FileHeader.Mode`).
//!
//! Свой разбор, а не крейт `zip`: тот тянет больше десятка зависимостей, а
//! здесь нужно прочесть два архива Chrome for Testing так же, как их читает Go.
//! Тексты ошибок — Go-шные (`zip: not a valid zip file`, `open <путь>: is a
//! directory`), кроме ошибок самого deflate (`flate: corrupt input`, без
//! смещения).
//!
//! Как у Go:
//! - записи — по центральному каталогу, по порядку; путь — `filepath.Join`
//!   каталога и имени (`/abs` — внутри каталога, `a/../b` — `b`); если он не
//!   внутри каталога, это ошибка `unzip: entry escapes dest: <имя>`, а записи
//!   до неё уже на диске;
//! - каталог — запись с `/` в конце или с типом каталога, создаётся с 0755;
//!   файл — с правами из атрибутов (unix — `st_mode` с setuid, setgid и sticky;
//!   msdos — 0666, у каталога 0777, «только чтение» снимает запись); нулевой
//!   режим — 0644. Ссылка, канал и т. п. пишутся обычным файлом со своим
//!   содержимым, режим — права из атрибутов;
//! - существующий файл перезаписывается (`O_TRUNC`), его права не меняются;
//! - размер сверяется всегда, CRC — если он не 0 или есть дескриптор данных.

use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use ulov_config::UnixMode;

const SIG_LOCAL: u32 = 0x0403_4b50;
const SIG_CENTRAL: u32 = 0x0201_4b50;
const SIG_END64_LOCATOR: u32 = 0x0706_4b50;
const SIG_END64: u32 = 0x0606_4b50;
const SIG_DESCRIPTOR: u32 = 0x0807_4b50;
const END_LEN: usize = 22;
const CENTRAL_LEN: usize = 46;
const LOCAL_LEN: usize = 30;
const END64_LOCATOR_LEN: u64 = 20;
const END64_LEN: usize = 56;
const DESCRIPTOR_LEN: u64 = 16;

const CREATOR_FAT: u16 = 0;
const CREATOR_UNIX: u16 = 3;
const CREATOR_NTFS: u16 = 11;
const CREATOR_VFAT: u16 = 14;
const CREATOR_MACOSX: u16 = 19;

const S_IFMT: u32 = 0o170000;
const S_IFSOCK: u32 = 0o140000;
const S_IFLNK: u32 = 0o120000;
const S_IFBLK: u32 = 0o060000;
const S_IFDIR: u32 = 0o040000;
const S_IFCHR: u32 = 0o020000;
const S_IFIFO: u32 = 0o010000;

const ERR_FORMAT: &str = "zip: not a valid zip file";
const ERR_ALGORITHM: &str = "zip: unsupported compression algorithm";
const ERR_CHECKSUM: &str = "zip: checksum error";
const ERR_UNEXPECTED_EOF: &str = "unexpected EOF";
const ERR_EOF: &str = "EOF";

/// Запись центрального каталога.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub name: Vec<u8>,
    creator: u16,
    flags: u16,
    method: u16,
    crc: u32,
    csize: u64,
    usize: u64,
    ext_attrs: u32,
    /// Смещение локального заголовка от начала файла (с `baseOffset`).
    offset: u64,
}

/// `FileHeader.Mode` в том виде, в каком его использует `unzip`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mode {
    /// Права и setuid, setgid, sticky — то, что уйдёт в `open(2)`.
    perm: u32,
    dir: bool,
    /// `mode == 0`: ни прав, ни типа.
    zero: bool,
}

impl Entry {
    fn mode(&self) -> Mode {
        let (mut perm, mut dir, mut typed) = (0, false, false);
        match self.creator >> 8 {
            CREATOR_UNIX | CREATOR_MACOSX => {
                let m = self.ext_attrs >> 16;
                perm = m & 0o7777;
                typed = matches!(
                    m & S_IFMT,
                    S_IFBLK | S_IFCHR | S_IFDIR | S_IFIFO | S_IFLNK | S_IFSOCK
                );
                dir = m & S_IFMT == S_IFDIR;
            }
            CREATOR_NTFS | CREATOR_VFAT | CREATOR_FAT => {
                if self.ext_attrs & 0x10 != 0 {
                    dir = true;
                    typed = true;
                    perm = 0o777;
                } else {
                    perm = 0o666;
                }
                if self.ext_attrs & 0x01 != 0 {
                    perm &= !0o222;
                }
            }
            _ => {}
        }
        if self.name.last() == Some(&b'/') {
            dir = true;
            typed = true;
        }
        Mode {
            perm,
            dir,
            zero: perm == 0 && !typed,
        }
    }
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().expect("4 байта"))
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().expect("8 байт"))
}

/// `ReaderAt.ReadAt` файла: неполное чтение — `EOF`, как у `os.File`.
fn read_at(f: &mut File, off: u64, buf: &mut [u8]) -> Result<(), String> {
    f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    let mut done = 0;
    while done < buf.len() {
        match f.read(&mut buf[done..]) {
            Ok(0) => return Err(ERR_EOF.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// Всё от `off` до конца файла.
fn read_from(f: &mut File, off: u64) -> Result<Vec<u8>, String> {
    let mut rest = Vec::new();
    f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    f.read_to_end(&mut rest).map_err(|e| e.to_string())?;
    Ok(rest)
}

/// `findSignatureInBlock`: последняя сигнатура конца каталога; если её
/// комментарий не помещается в блок — нет ничего (дальше не ищется).
fn find_signature_in_block(b: &[u8]) -> Option<usize> {
    let mut i = b.len().checked_sub(END_LEN)?;
    loop {
        if b[i..i + 4] == *b"PK\x05\x06" {
            let n = usize::from(u16_at(b, i + END_LEN - 2));
            return (n + END_LEN + i <= b.len()).then_some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

/// Конец центрального каталога (`readDirectoryEnd`): число записей, смещение
/// каталога и `baseOffset` — длина данных перед архивом.
struct DirEnd {
    records: u64,
    dir_offset: u64,
    base: i64,
}

fn read_directory_end(f: &mut File, size: u64) -> Result<DirEnd, String> {
    let mut found = None;
    for (i, want) in [1024u64, 65 * 1024].into_iter().enumerate() {
        let len = want.min(size);
        let mut buf = vec![0u8; len as usize];
        read_at(f, size - len, &mut buf)?;
        if let Some(p) = find_signature_in_block(&buf) {
            found = Some((buf[p..].to_vec(), size - len + p as u64));
            break;
        }
        if i == 1 || len == size {
            return Err(ERR_FORMAT.into());
        }
    }
    let (b, mut end_offset) = found.ok_or_else(|| ERR_FORMAT.to_string())?;
    let mut records = u64::from(u16_at(&b, 10));
    let mut dir_size = u64::from(u32_at(&b, 12));
    let mut dir_offset = u64::from(u32_at(&b, 16));
    if usize::from(u16_at(&b, 20)) > b.len() - END_LEN {
        return Err("zip: invalid comment length".into());
    }
    // У Go и размер каталога сравнивается с 0xffff, а не с 0xffffffff.
    if (records == 0xffff || dir_size == 0xffff || dir_offset == 0xffff_ffff)
        && let Some(p) = find_directory64_end(f, end_offset)?
    {
        end_offset = p;
        let mut e = [0u8; END64_LEN];
        read_at(f, p, &mut e)?;
        if u32_at(&e, 0) != SIG_END64 {
            return Err(ERR_FORMAT.into());
        }
        records = u64_at(&e, 32);
        dir_size = u64_at(&e, 40);
        dir_offset = u64_at(&e, 48);
    }
    let max = i64::MAX as u64;
    if dir_size > max || dir_offset > max {
        return Err(ERR_FORMAT.into());
    }
    let mut base = (end_offset as i64)
        .wrapping_sub(dir_size as i64)
        .wrapping_sub(dir_offset as i64);
    let start = base.wrapping_add(dir_offset as i64);
    if start < 0 || start as u64 >= size {
        return Err(ERR_FORMAT.into());
    }
    if base > 0 {
        let rest = read_from(f, dir_offset)?;
        if matches!(read_directory_header(&rest), Header::Entry(..)) {
            base = 0;
        }
    }
    Ok(DirEnd {
        records,
        dir_offset,
        base,
    })
}

/// `findDirectory64End`: смещение конца каталога ZIP64 из локатора, если он есть.
fn find_directory64_end(f: &mut File, end_offset: u64) -> Result<Option<u64>, String> {
    let Some(loc) = end_offset.checked_sub(END64_LOCATOR_LEN) else {
        return Ok(None);
    };
    let mut b = [0u8; END64_LOCATOR_LEN as usize];
    read_at(f, loc, &mut b)?;
    if u32_at(&b, 0) != SIG_END64_LOCATOR || u32_at(&b, 4) != 0 || u32_at(&b, 16) != 1 {
        return Ok(None);
    }
    let p = u64_at(&b, 8);
    // Отрицательный int64 у Go — «нет».
    Ok((p <= i64::MAX as u64).then_some(p))
}

/// Итог `readDirectoryHeader`.
enum Header {
    /// Запись и её длина в байтах.
    Entry(Entry, usize),
    /// `ErrFormat` или `ErrUnexpectedEOF`: конец списка.
    Stop(&'static str),
    /// Прочие ошибки (`EOF`) — ошибка всего архива.
    Fail(&'static str),
}

fn read_directory_header(b: &[u8]) -> Header {
    if b.is_empty() {
        return Header::Fail(ERR_EOF);
    }
    if b.len() < CENTRAL_LEN {
        return Header::Stop(ERR_UNEXPECTED_EOF);
    }
    if u32_at(b, 0) != SIG_CENTRAL {
        return Header::Stop(ERR_FORMAT);
    }
    let (nlen, xlen, clen) = (
        usize::from(u16_at(b, 28)),
        usize::from(u16_at(b, 30)),
        usize::from(u16_at(b, 32)),
    );
    let need = nlen + xlen + clen;
    let rest = b.len() - CENTRAL_LEN;
    if need > 0 && rest == 0 {
        return Header::Fail(ERR_EOF);
    }
    if rest < need {
        return Header::Stop(ERR_UNEXPECTED_EOF);
    }
    let mut e = Entry {
        name: b[CENTRAL_LEN..CENTRAL_LEN + nlen].to_vec(),
        creator: u16_at(b, 4),
        flags: u16_at(b, 8),
        method: u16_at(b, 10),
        crc: u32_at(b, 16),
        csize: u64::from(u32_at(b, 20)),
        usize: u64::from(u32_at(b, 24)),
        ext_attrs: u32_at(b, 38),
        offset: u64::from(u32_at(b, 42)),
    };
    let extra = &b[CENTRAL_LEN + nlen..CENTRAL_LEN + nlen + xlen];
    if !zip64_extra(&mut e, extra) {
        return Header::Stop(ERR_FORMAT);
    }
    Header::Entry(e, CENTRAL_LEN + need)
}

/// Поле ZIP64 (0x0001): 64-битные размеры и смещение — только те, что в
/// заголовке записаны как 0xFFFFFFFF, по порядку. `false` — `ErrFormat`.
fn zip64_extra(e: &mut Entry, mut extra: &[u8]) -> bool {
    let mut need_u = e.usize == 0xffff_ffff;
    let mut need_c = e.csize == 0xffff_ffff;
    let mut need_off = e.offset == 0xffff_ffff;
    while extra.len() >= 4 {
        let (id, len) = (u16_at(extra, 0), usize::from(u16_at(extra, 2)));
        extra = &extra[4..];
        if extra.len() < len {
            break;
        }
        let mut field = &extra[..len];
        extra = &extra[len..];
        if id != 0x0001 {
            continue;
        }
        for (need, v) in [
            (&mut need_u, &mut e.usize),
            (&mut need_c, &mut e.csize),
            (&mut need_off, &mut e.offset),
        ] {
            if !*need {
                continue;
            }
            *need = false;
            if field.len() < 8 {
                return false;
            }
            *v = u64_at(field, 0);
            field = &field[8..];
        }
    }
    // Размер 0xFFFFFFFF без ZIP64 Go допускает (42.zip), прочее — нет.
    !(need_c || need_off)
}

/// Центральный каталог (`Reader.init`): записи читаются, пока заголовок
/// годен, а число сверяется по модулю 65536.
pub(crate) fn read_dir(f: &mut File) -> Result<Vec<Entry>, String> {
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let end = read_directory_end(f, size)?;
    let rest = read_from(f, end.base.wrapping_add(end.dir_offset as i64) as u64)?;
    let mut entries = Vec::new();
    let mut at = 0;
    let stop = loop {
        match read_directory_header(&rest[at..]) {
            Header::Entry(mut e, len) => {
                e.offset = (e.offset as i64).wrapping_add(end.base) as u64;
                entries.push(e);
                at += len;
            }
            Header::Stop(err) => break err,
            Header::Fail(err) => return Err(err.into()),
        }
    };
    if entries.len() as u16 != end.records as u16 {
        return Err(stop.into());
    }
    Ok(entries)
}

/// Данные записи: `File.Open` до первого байта. Ошибки заголовка и метода —
/// здесь, раньше, чем создан файл.
struct EntryReader<'a> {
    inner: Box<dyn Read + 'a>,
    /// Где лежит дескриптор данных, если он есть.
    descriptor: Option<u64>,
}

fn open_entry<'a>(f: &'a mut File, e: &Entry) -> Result<EntryReader<'a>, String> {
    let mut h = [0u8; LOCAL_LEN];
    read_at(f, e.offset, &mut h)?;
    if u32_at(&h, 0) != SIG_LOCAL {
        return Err(ERR_FORMAT.into());
    }
    let body = e.offset + LOCAL_LEN as u64 + u64::from(u16_at(&h, 26)) + u64::from(u16_at(&h, 28));
    if e.method != 0 && e.method != 8 {
        return Err(ERR_ALGORITHM.into());
    }
    let descriptor = (e.flags & 0x8 != 0).then(|| body.wrapping_add(e.csize));
    f.seek(SeekFrom::Start(body))
        .map_err(|err| err.to_string())?;
    let raw = BufReader::new(f.take(e.csize));
    let inner: Box<dyn Read + 'a> = if e.method == 0 {
        Box::new(raw)
    } else {
        Box::new(flate2::read::DeflateDecoder::new(raw))
    };
    Ok(EntryReader { inner, descriptor })
}

/// `readDataDescriptor`: CRC из дескриптора (с сигнатурой или без) должен
/// совпасть с CRC каталога; нехватка байтов — `unexpected EOF`.
fn check_descriptor(src: &Path, off: u64, crc: u32) -> Result<(), String> {
    let mut f = File::open(src).map_err(|e| go_path_error("open", src, &e))?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let mut b = vec![0u8; size.saturating_sub(off).min(DESCRIPTOR_LEN) as usize];
    if !b.is_empty() {
        read_at(&mut f, off, &mut b)?;
    }
    if b.len() < 4 {
        return Err(ERR_UNEXPECTED_EOF.into());
    }
    let start = if u32_at(&b, 0) == SIG_DESCRIPTOR {
        4
    } else {
        0
    };
    if b.len() < start + 12 {
        return Err(ERR_UNEXPECTED_EOF.into());
    }
    if u32_at(&b, start) != crc {
        return Err(ERR_CHECKSUM.into());
    }
    Ok(())
}

/// `io.Copy` из `checksumReader` в файл: байты, после которых размер
/// превышен, уже не пишутся; CRC сверяется в конце.
fn copy_entry(
    src: &Path,
    e: &Entry,
    r: &mut EntryReader<'_>,
    out: &mut File,
    target: &Path,
) -> Result<(), String> {
    let mut h = crc32fast::Hasher::new();
    let mut n: u64 = 0;
    let mut buf = vec![0u8; 32 << 10];
    loop {
        let k = match r.inner.read(&mut buf) {
            Ok(k) => k,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
                return Err("flate: corrupt input".into());
            }
            // Поток deflate оборвался (у Go — `io.ErrUnexpectedEOF` из flate).
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(ERR_UNEXPECTED_EOF.into());
            }
            Err(err) => return Err(err.to_string()),
        };
        n += k as u64;
        if n > e.usize {
            return Err(ERR_FORMAT.into());
        }
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        out.write_all(&buf[..k])
            .map_err(|err| go_path_error("write", target, &err))?;
    }
    if n != e.usize {
        return Err(ERR_UNEXPECTED_EOF.into());
    }
    let sum = h.finalize();
    match r.descriptor {
        Some(off) => {
            check_descriptor(src, off, e.crc)?;
            if sum != e.crc {
                return Err(ERR_CHECKSUM.into());
            }
        }
        None if e.crc != 0 && sum != e.crc => return Err(ERR_CHECKSUM.into()),
        None => {}
    }
    Ok(())
}

/// `filepath.Clean` для Unix, над байтами.
pub(crate) fn go_clean(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let rooted = path[0] == b'/';
    let mut parts: Vec<&[u8]> = Vec::new();
    for p in path.split(|&b| b == b'/') {
        match p {
            b"" | b"." => {}
            b".." => match parts.last() {
                Some(&last) if last != b".." => {
                    parts.pop();
                }
                _ if rooted => {}
                _ => parts.push(p),
            },
            p => parts.push(p),
        }
    }
    let mut out = Vec::new();
    if rooted {
        out.push(b'/');
    }
    out.extend_from_slice(&parts.join(&b'/'));
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

/// Путь байтами, как строка у Go. На Windows — с `/`: её API их понимает.
pub fn path_bytes(p: &Path) -> Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Cow::Borrowed(p.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    Cow::Owned(p.to_string_lossy().replace('\\', "/").into_bytes())
}

pub fn bytes_path(b: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(b))
    }
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(b).into_owned())
}

/// `filepath.Join(dir, name)`.
pub fn go_join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let joined = match (dir.is_empty(), name.is_empty()) {
        (true, true) => return Vec::new(),
        (false, true) => dir.to_vec(),
        (true, false) => name.to_vec(),
        (false, false) => [dir, b"/", name].concat(),
    };
    go_clean(&joined)
}

/// `filepath.Dir`.
fn go_dir(path: &[u8]) -> Vec<u8> {
    let i = path.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
    go_clean(&path[..i])
}

/// `filepath.Abs`.
fn go_abs(path: &[u8]) -> Result<Vec<u8>, String> {
    if bytes_path(path).is_absolute() {
        return Ok(go_clean(path));
    }
    let cwd = std::env::current_dir().map_err(|e| format!("getwd: {}", go_errno_text(&e)))?;
    Ok(go_join(&path_bytes(&cwd), path))
}

/// `*fs.PathError` Go: `<операция> <путь>: <текст errno>`.
pub fn go_path_error(op: &str, path: &Path, e: &io::Error) -> String {
    format!("{op} {}: {}", path.display(), go_errno_text(e))
}

/// Текст errno, как у `syscall.Errno.Error()`: strerror со строчной первой
/// буквой и без «(os error N)».
pub(crate) fn go_errno_text(e: &io::Error) -> String {
    let text = e.to_string();
    let text = match e.raw_os_error() {
        Some(code) => text
            .strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&text)
            .to_string(),
        None => text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => text,
    }
}

/// `os.MkdirAll(path, perm)`.
pub fn go_mkdir_all(path: &[u8], perm: u32) -> Result<(), String> {
    let p = bytes_path(path);
    if let Ok(m) = std::fs::metadata(&p) {
        if m.is_dir() {
            return Ok(());
        }
        return Err(format!("mkdir {}: not a directory", p.display()));
    }
    let mut i = path.len();
    while i > 0 && path[i - 1] == b'/' {
        i -= 1;
    }
    while i > 0 && path[i - 1] != b'/' {
        i -= 1;
    }
    let parent = &path[..i.saturating_sub(1)];
    if !parent.is_empty() {
        go_mkdir_all(parent, perm)?;
    }
    match std::fs::DirBuilder::new().unix_mode(perm).create(&p) {
        Ok(()) => Ok(()),
        Err(e) => {
            if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                return Ok(());
            }
            Err(go_path_error("mkdir", &p, &e))
        }
    }
}

/// `unzip(src, destDir)` из `core/chrome_pin.go`.
pub(crate) fn unzip(src: &Path, dest: &Path) -> Result<(), String> {
    let mut f = File::open(src).map_err(|e| go_path_error("open", src, &e))?;
    let entries = read_dir(&mut f)?;
    let dest_b = path_bytes(dest);
    let mut clean_dest = go_abs(&dest_b)?;
    clean_dest.push(b'/');
    for e in &entries {
        let target = go_join(&dest_b, &e.name);
        let mut abs = go_abs(&target)?;
        abs.push(b'/');
        // Windows понимает в имени ещё `\` и `C:`; в архивах браузеров их нет.
        let foreign = cfg!(windows) && e.name.iter().any(|b| matches!(b, b'\\' | b':'));
        if foreign || !abs.starts_with(&clean_dest) {
            return Err(format!(
                "unzip: entry escapes dest: {}",
                String::from_utf8_lossy(&e.name)
            ));
        }
        let mode = e.mode();
        if mode.dir {
            go_mkdir_all(&target, 0o755)?;
            continue;
        }
        go_mkdir_all(&go_dir(&target), 0o755)?;
        let mut reader = open_entry(&mut f, e)?;
        let target = bytes_path(&target);
        let mut out = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .unix_mode(if mode.zero { 0o644 } else { mode.perm })
            .open(&target)
            .map_err(|err| go_path_error("open", &target, &err))?;
        copy_entry(src, e, &mut reader, &mut out, &target)?;
    }
    Ok(())
}

/// Распаковка во временный каталог `stage` (на той же файловой системе) и
/// перенос верхнего уровня архива в `dest` (прежнее с тем же именем
/// убирается). Неудачная или прерванная распаковка `dest` не трогает.
pub(crate) fn unzip_staged(src: &Path, dest: &Path, stage: &Path) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(stage);
    let result = unzip(src, stage).and_then(|()| {
        let items = std::fs::read_dir(stage).map_err(|e| go_path_error("open", stage, &e))?;
        for item in items {
            let item = item.map_err(|e| e.to_string())?;
            let to = dest.join(item.file_name());
            match std::fs::symlink_metadata(&to) {
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&to),
                Ok(_) => std::fs::remove_file(&to),
                Err(_) => Ok(()),
            }
            .map_err(|e| go_path_error("remove", &to, &e))?;
            std::fs::rename(item.path(), &to).map_err(|e| {
                format!(
                    "rename {} {}: {}",
                    item.path().display(),
                    to.display(),
                    go_errno_text(&e)
                )
            })?;
        }
        Ok(())
    });
    let _ = std::fs::remove_dir_all(stage);
    result
}

/// `_ = os.Chmod(path, mode)`.
pub(crate) fn chmod(path: &Path, mode: u32) {
    let _ = ulov_config::set_unix_mode(path, mode);
}
