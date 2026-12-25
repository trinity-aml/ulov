//! Сведения о дорожках в `Data/tracks` — `DB` из пакета `tracks` jacred-go
//! (`Load`, `GetByMagnet`, `Put`, `Languages`). Сам анализ (очередь, ffprobe по
//! раздаче) — крейт `ulov-tracks`.
//!
//! Файл `Data/tracks/<2>/<1>/<37>` — JSON `{"streams": [...]}`, имя пути —
//! infohash раздачи в нижнем регистре.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use serde::Serialize;
use serde_json::Value;

use crate::bucket::TMP_SUFFIX;
use crate::{fsutil, go_decode_struct, gojson, lock, read, write};

/// Дорожка — поля `FFStream` из jacred-go. `Serialize` пишет то же, что
/// `json.Marshal` этой структуры: поля по порядку, пустые необязательные
/// опускаются, `index` и три поля кодека есть всегда. Число за указателем
/// опускается, только если его нет: `width: 0` пишется.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FfStream {
    pub index: i64,
    pub codec_name: String,
    pub codec_long_name: String,
    pub codec_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coded_width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coded_height: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sample_fmt: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sample_rate: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub channel_layout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub bit_rate: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<FfTags>,
}

go_decode_struct!(FfStream, "an ffprobe stream", {
    "index" => index,
    "codec_name" => codec_name,
    "codec_long_name" => codec_long_name,
    "codec_type" => codec_type,
    "width" => width,
    "height" => height,
    "coded_width" => coded_width,
    "coded_height" => coded_height,
    "sample_fmt" => sample_fmt,
    "sample_rate" => sample_rate,
    "channels" => channels,
    "channel_layout" => channel_layout,
    "bit_rate" => bit_rate,
    "tags" => tags,
});

/// Теги дорожки (`FFTags`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FfTags {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub language: String,
    #[serde(rename = "BPS", skip_serializing_if = "String::is_empty")]
    pub bps: String,
    #[serde(rename = "DURATION", skip_serializing_if = "String::is_empty")]
    pub duration: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
}

go_decode_struct!(FfTags, "ffprobe stream tags", {
    "language" => language,
    "BPS" => bps,
    "DURATION" => duration,
    "title" => title,
});

/// Вывод `ffprobe -show_streams` и содержимое файла `Data/tracks` (`FFProbeModel`).
#[derive(Default)]
struct FfProbeModel {
    streams: Vec<FfStream>,
}

go_decode_struct!(FfProbeModel, "an ffprobe result", {
    "streams" => streams,
});

/// `json.Unmarshal` в `FFProbeModel`: дорожки из вывода ffprobe или файла
/// `Data/tracks`. Дорожек может и не быть — это не ошибка.
pub fn parse_model(body: &[u8]) -> Result<Vec<FfStream>, String> {
    gojson::unmarshal::<FfProbeModel>(body)
        .map(|m| m.streams)
        .map_err(|e| e.to_string())
}

/// `json.Marshal(FFProbeModel{Streams: streams})`.
fn marshal_model(streams: &[FfStream]) -> String {
    #[derive(Serialize)]
    struct Model<'a> {
        streams: &'a [FfStream],
    }
    let text =
        serde_json::to_string(&Model { streams }).expect("в структуре только строки и числа");
    gojson::escape_html(&text)
}

impl FfStream {
    /// Дорожка как значение JSON — для ответов сервера.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("в структуре только строки и числа")
    }
}

/// Набор infohash, для которых в `Data/tracks` есть файл.
pub struct TracksDb {
    dir: PathBuf,
    present: RwLock<HashSet<String>>,
    /// Файлы пишутся по одному: временное имя у двух записей одной раздачи общее.
    writing: Mutex<()>,
}

impl TracksDb {
    pub fn new(data_dir: impl AsRef<Path>) -> TracksDb {
        TracksDb {
            dir: data_dir.as_ref().join("tracks"),
            present: RwLock::new(HashSet::new()),
            writing: Mutex::new(()),
        }
    }

    /// Обходит `Data/tracks` (`DB.Load`). Учитываются файлы ровно на третьем
    /// уровне и не короче 16 байт, кроме недописанных ([`TracksDb::put`]).
    /// Каталога нет — набор пуст.
    pub fn load(&self) -> io::Result<usize> {
        let mut loaded = HashSet::new();
        let dirs = match fs::read_dir(&self.dir) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        for a in dirs {
            let a = a?;
            if !a.file_type()?.is_dir() {
                continue;
            }
            for b in fs::read_dir(a.path())? {
                let b = b?;
                if !b.file_type()?.is_dir() {
                    continue;
                }
                for c in fs::read_dir(b.path())? {
                    let c = c?;
                    let meta = c.metadata()?;
                    if meta.is_dir() || meta.len() < 16 {
                        continue;
                    }
                    let hash = format!(
                        "{}{}{}",
                        a.file_name().to_string_lossy(),
                        b.file_name().to_string_lossy(),
                        c.file_name().to_string_lossy()
                    );
                    if hash.ends_with(TMP_SUFFIX) {
                        continue;
                    }
                    loaded.insert(crate::gostr::to_lower(&hash));
                }
            }
        }
        let n = loaded.len();
        *write(&self.present) = loaded;
        Ok(n)
    }

    pub fn count(&self) -> usize {
        read(&self.present).len()
    }

    fn path(&self, infohash: &str) -> Option<PathBuf> {
        if infohash.len() != 40 || !infohash.is_ascii() {
            return None;
        }
        Some(
            self.dir
                .join(&infohash[..2])
                .join(&infohash[2..3])
                .join(&infohash[3..]),
        )
    }

    /// Дорожки раздачи по infohash (`GetByInfoHash`). Файл, который не читается,
    /// убирается из набора; файл, который не разбирается или пуст, — нет.
    pub fn get_by_info_hash(&self, infohash: &str) -> Option<Vec<FfStream>> {
        let infohash = crate::gostr::to_lower(infohash.trim());
        if !read(&self.present).contains(&infohash) {
            return None;
        }
        let path = self.path(&infohash)?;
        let body = match fs::read(&path) {
            Ok(b) => b,
            Err(_) => {
                write(&self.present).remove(&infohash);
                return None;
            }
        };
        parse_model(&body).ok().filter(|s| !s.is_empty())
    }

    /// Записывает дорожки раздачи (`Put`): файл — как `json.Marshal`
    /// `FFProbeModel`, раздача — в набор.
    ///
    /// Отличие от Go: через временный файл и переименование. Go пишет прямо в
    /// файл, и запись, оборванная падением, оставляет испорченный.
    pub fn put(&self, infohash: &str, streams: &[FfStream]) -> io::Result<()> {
        let invalid = |text: String| io::Error::new(io::ErrorKind::InvalidInput, text);
        if streams.is_empty() {
            return Err(invalid("empty ffprobe streams".into()));
        }
        let infohash = crate::gostr::to_lower(infohash.trim());
        let path = self
            .path(&infohash)
            .ok_or_else(|| invalid(format!("invalid infohash length: {}", infohash.len())))?;
        let body = marshal_model(streams);
        let _writing = lock(&self.writing);
        fsutil::write_atomic(&path, TMP_SUFFIX, |w| w.write_all(body.as_bytes()))?;
        write(&self.present).insert(infohash);
        Ok(())
    }

    /// `GetByMagnet(magnet, types, true)`: для раздачи с плохими типами
    /// (`TheBad`) — ничего. `types` — `None`, если в записи их нет вовсе.
    pub fn get_by_magnet(&self, magnet: &str, types: Option<&[String]>) -> Option<Vec<FfStream>> {
        if types.is_some_and(the_bad) {
            return None;
        }
        self.get_by_info_hash(&info_hash_from_magnet(magnet)?)
    }
}

/// `TheBad`: без типов, спорт, ТВ-шоу и документальные сериалы не анализируются.
pub fn the_bad(types: &[String]) -> bool {
    types.is_empty()
        || types.iter().any(|t| {
            matches!(
                crate::gostr::to_lower(t.trim()).as_str(),
                "sport" | "tvshow" | "docuserial"
            )
        })
}

/// Infohash из magnet, а если его нет — `None` ([`parse_info_hash`]).
pub fn info_hash_from_magnet(magnet: &str) -> Option<String> {
    parse_info_hash(magnet).ok()
}

/// `InfoHashFromMagnet`: 40 шестнадцатеричных знаков или 32 знака base32 после
/// `xt=urn:btih:`, в нижнем регистре. Ошибки — тексты Go.
pub fn parse_info_hash(magnet: &str) -> Result<String, &'static str> {
    let magnet = magnet.trim();
    if magnet.is_empty() {
        return Err("empty magnet");
    }
    let (_, rest) = magnet.split_once("xt=urn:btih:").ok_or("btih not found")?;
    let rest = rest.split('&').next().unwrap_or("").trim();
    if rest.len() == 40 && rest.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Ok(rest.to_ascii_lowercase());
    }
    if rest.len() == 32
        && let Some(decoded) = base32_decode(&rest.to_ascii_uppercase())
    {
        return Ok(decoded.iter().map(|b| format!("{b:02x}")).collect());
    }
    Err("unsupported btih format")
}

/// Base32 (RFC 4648) без выравнивания `=`.
fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        acc = acc << 5 | u32::from(v);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// `Languages`: языки записи и языки звуковых дорожек, в нижнем регистре, без
/// повторов, по алфавиту. Пусто — `None` (в Go nil-срез).
pub fn languages(existing: &[String], streams: &[FfStream]) -> Option<Vec<String>> {
    let mut uniq = BTreeSet::new();
    for l in existing {
        let l = crate::gostr::to_lower(l.trim());
        if !l.is_empty() {
            uniq.insert(l);
        }
    }
    for s in streams {
        if s.codec_type != "audio" {
            continue;
        }
        let Some(tags) = &s.tags else { continue };
        let l = crate::gostr::to_lower(tags.language.trim());
        if !l.is_empty() {
            uniq.insert(l);
        }
    }
    (!uniq.is_empty()).then(|| uniq.into_iter().collect())
}
