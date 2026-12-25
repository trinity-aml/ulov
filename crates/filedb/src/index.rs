//! Индекс `masterDb.bz` (ключ бакета → время обновления и FILETIME) и
//! «быстрый» индекс для поиска (часть ключа → ключи).

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use flate2::read::MultiGzDecoder;
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::bucket;
use crate::gotime::{self, GoTime};

/// Ключ бакета. Один на весь индекс: карты и списки держат на него ссылки. Когда у
/// каждого была своя строка, 593 тысячи ключей занимали 700 МБ.
pub type Key = Arc<str>;

/// Ключи и их записи.
pub(crate) type Master = HashMap<Key, TorrentInfo>;

/// Запись индекса: когда бакет обновлялся. `fileTime` — то же время в FILETIME;
/// по нему идёт синхронизация (`/sync/fdb`), поэтому он хранится, а не считается.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TorrentInfo {
    pub update_time: GoTime,
    pub file_time: i64,
}

impl TorrentInfo {
    pub(crate) fn at(t: GoTime) -> TorrentInfo {
        TorrentInfo {
            update_time: t,
            file_time: gotime::to_file_time_utc(t),
        }
    }
}

impl Serialize for TorrentInfo {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(2))?;
        m.serialize_entry("updateTime", &gotime::format_rfc3339_nano(self.update_time))?;
        m.serialize_entry("fileTime", &self.file_time)?;
        m.end()
    }
}

/// Разбор как у `json.Unmarshal` в структуру Go: имена полей без учёта
/// регистра, неизвестные поля пропускаются, `null` оставляет нулевое значение,
/// время — строгий RFC 3339 (`time.Time.UnmarshalJSON`). Любая ошибка — ошибка
/// всего файла, и индекс пересобирается по бакетам.
impl<'de> Deserialize<'de> for TorrentInfo {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = TorrentInfo;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object with updateTime and fileTime")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TorrentInfo, A::Error> {
                let mut info = TorrentInfo {
                    update_time: gotime::ZERO,
                    file_time: 0,
                };
                while let Some(key) = map.next_key::<String>()? {
                    if key.eq_ignore_ascii_case("updateTime") {
                        if let Some(s) = map.next_value::<Option<String>>()? {
                            info.update_time =
                                gotime::parse_rfc3339_strict(&s).ok_or_else(|| {
                                    de::Error::custom(format!("bad updateTime {s:?}"))
                                })?;
                        }
                    } else if key.eq_ignore_ascii_case("fileTime") {
                        if let Some(ft) = map.next_value::<Option<i64>>()? {
                            info.file_time = ft;
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(info)
            }
        }
        d.deserialize_map(V)
    }
}

/// Читает `masterDb.bz`: gzip с JSON, а если это не gzip — простой JSON (`readMasterDb`).
pub(crate) fn read_master_db(path: &Path) -> io::Result<Master> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 2];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    let decoded = if n == 2 && magic == [0x1f, 0x8b] {
        let reader = BufReader::with_capacity(1 << 16, MultiGzDecoder::new(BufReader::new(file)));
        decode_master(reader)
    } else {
        let reader = BufReader::with_capacity(1 << 16, file);
        decode_master(reader)
    };
    decoded.map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to decode masterDb: {e}"),
        )
    })
}

fn decode_master(reader: impl Read) -> serde_json::Result<Master> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Master;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Master, A::Error> {
            let mut out = Master::new();
            while let Some((key, info)) = map.next_entry::<String, TorrentInfo>()? {
                out.insert(key.into(), info);
            }
            Ok(out)
        }
    }
    serde_json::Deserializer::from_reader(reader).deserialize_map(V)
}

/// Записывает индекс атомарно (`<путь>.tmp` → fsync → rename), ключи по порядку,
/// как `encoding/json` пишет карту.
pub(crate) fn write_master_db(path: &Path, master: &Master) -> io::Result<()> {
    struct Sorted<'a>(Vec<(&'a Key, &'a TorrentInfo)>);
    impl Serialize for Sorted<'_> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let mut m = s.serialize_map(Some(self.0.len()))?;
            for (k, v) in &self.0 {
                m.serialize_entry(k, v)?;
            }
            m.end()
        }
    }
    let mut entries: Vec<_> = master.iter().collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let sorted = Sorted(entries);
    crate::fsutil::write_atomic(path, bucket::TMP_SUFFIX, |w: &mut dyn Write| {
        bucket::encode_gzip_json(w, &sorted)
    })
}

/// Часть ключа (до или после `:`) — место в самом ключе, а не копия.
#[derive(Debug, Clone)]
pub(crate) struct Part {
    key: Key,
    start: u32,
    end: u32,
}

impl Part {
    /// `part` — срез самого `key`.
    fn new(key: &Key, part: &str) -> Part {
        let start = part.as_ptr() as usize - key.as_ptr() as usize;
        let at = |n: usize| u32::try_from(n).expect("a key is shorter than 4 GiB");
        Part {
            key: Arc::clone(key),
            start: at(start),
            end: at(start + part.len()),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.key[self.start as usize..self.end as usize]
    }
}

impl Borrow<str> for Part {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for Part {
    fn eq(&self, other: &Part) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Part {}

impl PartialOrd for Part {
    fn partial_cmp(&self, other: &Part) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Part {
    fn cmp(&self, other: &Part) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

/// Ключи с общей частью: по порядку, без повторов. Почти всегда ключ один, и
/// отдельная память ему не нужна.
#[derive(Debug, Clone)]
pub(crate) enum Keys {
    One(Key),
    Many(Vec<Key>),
}

impl Keys {
    pub fn as_slice(&self) -> &[Key] {
        match self {
            Keys::One(k) => std::slice::from_ref(k),
            Keys::Many(v) => v,
        }
    }

    fn insert(&mut self, key: &Key) {
        let Err(pos) = self.as_slice().binary_search(key) else {
            return;
        };
        if let Keys::One(k) = self {
            *self = Keys::Many(vec![Arc::clone(k)]);
        }
        if let Keys::Many(v) = self {
            v.insert(pos, Arc::clone(key));
        }
    }

    /// Убирает ключ; `false` — не осталось ни одного.
    fn remove(&mut self, key: &str) -> bool {
        match self {
            Keys::One(k) => **k != *key,
            Keys::Many(v) => {
                v.retain(|k| **k != *key);
                !v.is_empty()
            }
        }
    }
}

/// Индекс в памяти. `version` меняется при каждом изменении: по нему видно,
/// изменился ли индекс, пока шла запись на диск, и устарел ли отсортированный кэш.
#[derive(Debug, Default)]
pub(crate) struct Index {
    pub master: Master,
    /// Часть ключа (до или после `:`) → отсортированные ключи без повторов.
    /// Упорядочен, чтобы неточный подбор с лимитом чтения брал части по
    /// алфавиту: в Go это обход карты, и набор ключей случаен.
    pub fast: BTreeMap<Part, Keys>,
    pub version: u64,
}

impl Index {
    /// Строит быстрый индекс по всем ключам.
    pub fn from_master(master: Master) -> Index {
        let mut index = Index::default();
        for key in master.keys() {
            index.add_parts(key, |part| part);
        }
        index.master = master;
        index
    }

    /// Добавляет или обновляет ключ.
    pub fn upsert(&mut self, key: &str, info: TorrentInfo) {
        let key = match self.master.get_key_value(key) {
            Some((known, _)) => Arc::clone(known),
            None => Key::from(key),
        };
        self.add_parts(&key, str::trim);
        self.master.insert(key, info);
        self.version += 1;
    }

    fn add_parts(&mut self, key: &Key, clean: impl Fn(&str) -> &str) {
        for part in key.split(':').map(clean).filter(|p| !p.is_empty()) {
            match self.fast.get_mut(part) {
                Some(keys) => keys.insert(key),
                None => {
                    let part = Part::new(key, part);
                    self.fast.insert(part, Keys::One(Arc::clone(key)));
                }
            }
        }
    }

    /// Убирает ключ из обоих индексов. Ключ лежит только в списках своих частей,
    /// поэтому обходить весь быстрый индекс, как Go, не нужно.
    pub fn remove(&mut self, key: &str) {
        self.master.remove(key);
        for raw in key.split(':') {
            for part in [raw, raw.trim()] {
                if self.fast.get_mut(part).is_some_and(|k| !k.remove(key)) {
                    self.fast.remove(part);
                }
            }
        }
        self.version += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(idx: &Index) -> Vec<(&str, Vec<&str>)> {
        idx.fast
            .iter()
            .map(|(p, k)| (p.as_str(), k.as_slice().iter().map(|k| &**k).collect()))
            .collect()
    }

    fn at(secs: i64) -> TorrentInfo {
        TorrentInfo::at(GoTime::from_unix(secs, 0))
    }

    #[test]
    fn keys_are_found_by_their_parts() {
        let mut idx = Index::default();
        for (i, key) in ["имя:name", "z:name", "a:name", "имя:имя", "a:name"]
            .iter()
            .enumerate()
        {
            idx.upsert(key, at(i as i64));
            assert_eq!(idx.version, i as u64 + 1);
        }
        let all = [
            ("a", vec!["a:name"]),
            ("name", vec!["a:name", "z:name", "имя:name"]),
            ("z", vec!["z:name"]),
            ("имя", vec!["имя:name", "имя:имя"]),
        ];
        assert_eq!(parts(&idx), all);
        assert_eq!(idx.master["a:name"], at(4));
        // Тот же индекс, прочитанный с диска.
        assert_eq!(parts(&Index::from_master(idx.master.clone())), all);

        idx.remove("z:name");
        // Такого ключа нет, а части есть у других.
        idx.remove("a:имя");
        assert_eq!(idx.version, 7);
        idx.remove("имя:имя");
        assert_eq!(
            parts(&idx),
            [
                ("a", vec!["a:name"]),
                ("name", vec!["a:name", "имя:name"]),
                ("имя", vec!["имя:name"]),
            ]
        );
        idx.remove("a:name");
        idx.remove("имя:name");
        assert!(idx.master.is_empty() && idx.fast.is_empty());
    }

    /// Пробелы вокруг частей: у прочитанного индекса они остаются, у сохранённого
    /// бакета обрезаются, как у Go. Убирается и то и другое.
    #[test]
    fn spaces_around_parts() {
        let mut idx = Index::default();
        idx.upsert(" a : ", at(1));
        assert_eq!(parts(&idx), [("a", vec![" a : "])]);
        idx.remove(" a : ");
        assert!(idx.fast.is_empty());

        let master = Master::from([(Key::from(" a ::"), at(1))]);
        let mut idx = Index::from_master(master);
        assert_eq!(parts(&idx), [(" a ", vec![" a ::"])]);
        idx.remove(" a ::");
        assert!(idx.fast.is_empty());
    }

    /// Ради этого ключи и стали общими: у ключа одна строка на весь индекс.
    #[test]
    fn a_key_is_stored_once() {
        let mut idx = Index::default();
        idx.upsert("имя:name", at(1));
        idx.upsert("имя:other", at(1));
        idx.upsert("имя:name", at(2));
        let (key, _) = idx.master.get_key_value("имя:name").unwrap();
        for keys in idx.fast.values() {
            for k in keys.as_slice().iter().filter(|k| *k == key) {
                assert!(Arc::ptr_eq(k, key));
            }
        }
        // Карта, два списка и две части.
        assert_eq!(Arc::strong_count(key), 5);
    }
}
