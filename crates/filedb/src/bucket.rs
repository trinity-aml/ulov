//! Файл бакета: gzip с одним JSON-объектом `{url: запись}` и переводом строки
//! в конце. Порт `openReadPath`, `writeBucket`, `isCorruptBucketErr` и
//! `quarantineCorruptBucket`.
//!
//! Чтение повторяет снисходительность Go: берётся первое JSON-значение, а то,
//! что после него, не проверяется (в том числе контрольная сумма gzip, если
//! JSON уже прочитан). Неверный UTF-8 и одиночные суррогаты `\ud800` в строках
//! заменяются на U+FFFD, как делает `encoding/json`, — иначе бакет, который Go
//! читает, Rust счёл бы испорченным и убрал в карантин.
//!
//! Осознанное отличие: испорченный поток deflate после целого заголовка gzip
//! считается порчей файла. В Go это `flate.CorruptInputError`, которого нет в
//! списке `isCorruptBucketErr`, и такой бакет не уходит в карантин — каждое
//! сохранение в него падает, ровно то зависание, от которого карантин и заведён.

use std::fmt;
use std::fs;
use std::io::{self, BufWriter, IntoInnerError, Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::fsutil;
use crate::value::Bucket;

/// Суффикс недописанного бакета; пересборка индекса и снимки такие файлы пропускают.
pub(crate) const TMP_SUFFIX: &str = ".tmp";

/// Почему бакет не прочитан.
#[derive(Debug)]
pub enum BucketError {
    /// Файл не открылся или не прочитался (нет файла, нет прав, ошибка диска).
    Io { path: PathBuf, source: io::Error },
    /// Это не gzip или поток gzip испорчен.
    Gzip { path: PathBuf, source: io::Error },
    /// Внутри gzip не тот JSON.
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
}

impl BucketError {
    /// Файла нет — это не ошибка, а пустой бакет.
    pub fn is_not_found(&self) -> bool {
        matches!(self, BucketError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
    }

    /// Файл испорчен: не gzip, обрезан, синтаксическая ошибка JSON. Такой файл
    /// уходит в карантин. Значение не того типа (`{"url": "строка"}`) — не порча:
    /// JSON прочитался, и выбрасывать читаемые записи нельзя.
    pub fn is_corrupt(&self) -> bool {
        match self {
            BucketError::Io { .. } => false,
            BucketError::Gzip { .. } => true,
            BucketError::Json { source, .. } => source.is_syntax() || source.is_eof(),
        }
    }

    /// Файл, к которому относится ошибка.
    pub fn path(&self) -> &Path {
        match self {
            BucketError::Io { path, .. }
            | BucketError::Gzip { path, .. }
            | BucketError::Json { path, .. } => path,
        }
    }
}

impl fmt::Display for BucketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BucketError::Io { path, source } => write!(f, "open {}: {source}", path.display()),
            BucketError::Gzip { path, source } => {
                write!(
                    f,
                    "filedb: {} is not readable as gzip: {source}",
                    path.display()
                )
            }
            BucketError::Json { path, source } => {
                write!(f, "filedb: {} holds invalid JSON: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for BucketError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BucketError::Io { source, .. } | BucketError::Gzip { source, .. } => Some(source),
            BucketError::Json { source, .. } => Some(source),
        }
    }
}

/// Читает файл бакета. Верхний `null` читается как пустой бакет (Go вернул бы
/// nil-карту, на записи в которую упал бы).
pub(crate) fn read_bucket_file(path: &Path) -> Result<Bucket, BucketError> {
    let raw = fs::read(path).map_err(|source| BucketError::Io {
        path: path.to_owned(),
        source,
    })?;
    if raw.len() < 2 || raw[..2] != [0x1f, 0x8b] {
        let msg = if raw.is_empty() {
            "EOF"
        } else {
            "gzip: invalid header"
        };
        return Err(BucketError::Gzip {
            path: path.to_owned(),
            source: io::Error::new(io::ErrorKind::InvalidData, msg),
        });
    }
    let mut data = Vec::with_capacity(raw.len() * 8);
    let gzip_err = MultiGzDecoder::new(&raw[..]).read_to_end(&mut data).err();
    match decode_first_value(&data) {
        Ok(bucket) => Ok(bucket.unwrap_or_default()),
        Err(source) => Err(match gzip_err {
            Some(source) => BucketError::Gzip {
                path: path.to_owned(),
                source,
            },
            None => BucketError::Json {
                path: path.to_owned(),
                source,
            },
        }),
    }
}

/// Первое JSON-значение из байтов; хвост после него не проверяется (как
/// `json.Decoder.Decode`).
fn decode_first_value(data: &[u8]) -> Result<Option<Bucket>, serde_json::Error> {
    let text = String::from_utf8_lossy(data);
    // Go сначала проверяет синтаксис всего значения и только потом типы, поэтому
    // `{"a": "b": "c"}` для него — синтаксическая ошибка (порча файла), а не
    // ошибка типа, на которую serde наткнулся бы раньше.
    IgnoredAny::deserialize(&mut serde_json::Deserializer::from_str(&text))?;
    let typed = |s: &str| Option::<Bucket>::deserialize(&mut serde_json::Deserializer::from_str(s));
    match typed(&text) {
        Err(e) if e.is_syntax() => match replace_lone_surrogates(&text) {
            Some(fixed) => typed(&fixed),
            None => Err(e),
        },
        other => other,
    }
}

/// Заменяет в строках JSON экранированные одиночные суррогаты (`\ud800` без
/// пары) на `\ufffd`, как `encoding/json`. `None`, если заменять нечего.
fn replace_lone_surrogates(text: &str) -> Option<String> {
    fn hex4(b: &[u8]) -> Option<u16> {
        let s = std::str::from_utf8(b.get(..4)?).ok()?;
        u16::from_str_radix(s, 16).ok()
    }
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut in_string = false;
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => in_string = !in_string,
            b'\\' if in_string => {
                if b.get(i + 1) == Some(&b'u')
                    && let Some(cu) = hex4(&b[i + 2..])
                {
                    let paired = (0xD800..0xDC00).contains(&cu)
                        && b.get(i + 6..i + 8) == Some(b"\\u")
                        && hex4(&b[i + 8..]).is_some_and(|lo| (0xDC00..0xE000).contains(&lo));
                    if paired {
                        i += 12;
                        continue;
                    }
                    if (0xD800..0xE000).contains(&cu) {
                        out.push_str(&text[last..i]);
                        out.push_str("\\ufffd");
                        changed = true;
                        i += 6;
                        last = i;
                        continue;
                    }
                }
                i += 2;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if !changed {
        return None;
    }
    out.push_str(&text[last..]);
    Some(out)
}

/// Записывает бакет атомарно: временный файл → fsync → rename поверх старого.
/// Живой файл никогда не открывается на запись: на этом держатся и защита от
/// обрезанных бакетов после падения, и снимки на жёстких ссылках.
pub(crate) fn write_bucket_file(path: &Path, bucket: &Bucket) -> io::Result<()> {
    fsutil::write_atomic(path, TMP_SUFFIX, |w| encode_gzip_json(w, bucket))
}

/// gzip поверх JSON с `\n` в конце — как `json.Encoder.Encode` в gzip.Writer.
pub(crate) fn encode_gzip_json<T: serde::Serialize + ?Sized>(
    w: &mut dyn Write,
    value: &T,
) -> io::Result<()> {
    // serde_json пишет по нескольку байт, а каждый вызов архиватора стоит дорого: без
    // буфера индекс базы в 593 тысячи бакетов писался 12 с вместо одной.
    let gz = GzEncoder::new(w, Compression::default());
    let mut buf = BufWriter::with_capacity(1 << 16, gz);
    serde_json::to_writer(&mut buf, value)?;
    buf.write_all(b"\n")?;
    let gz = buf.into_inner().map_err(IntoInnerError::into_error)?;
    gz.finish()?;
    Ok(())
}

/// Переименовывает испорченный файл в `<путь>.corrupt`, чтобы следующая запись
/// создала свежий, а испорченная копия осталась для разбора. Если переименовать
/// не вышло — удаляет.
pub(crate) fn quarantine(path: &Path, cause: &BucketError) {
    let mut dst = path.as_os_str().to_owned();
    dst.push(".corrupt");
    match fs::rename(path, &dst) {
        Ok(()) => tracing::warn!(
            "filedb: quarantined corrupt bucket {} -> {} (cause={cause})",
            path.display(),
            Path::new(&dst).display()
        ),
        Err(rename_err) => {
            let _ = fs::remove_file(path);
            tracing::warn!(
                "filedb: quarantine failed for {} (removed instead): cause={cause} rename_err={rename_err}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_surrogates_become_replacement_chars() {
        let src = r#"{"a":"x\ud800y\udc00z\ud83d\ude00w\\ud800v\u0041","\ud800":1}"#;
        let fixed = replace_lone_surrogates(src).unwrap();
        assert_eq!(
            fixed,
            r#"{"a":"x\ufffdy\ufffdz\ud83d\ude00w\\ud800v\u0041","\ufffd":1}"#
        );
        assert_eq!(replace_lone_surrogates(r#"{"a":"\ud83d\ude00"}"#), None);
        assert_eq!(replace_lone_surrogates(r#"{"a":"\\ud800"}"#), None);
    }
}
