//! Чтение полей раздачи в обработчиках — как в пакете `server` jacred-go.
//!
//! Там свои `asString` и `asInt`, и они строже одноимённых из `filedb`:
//! строка — только строка, число из строки не разбирается.

use serde_json::Value;
use ulov_filedb::tracks::{self, TracksDb};
use ulov_filedb::{GoTime, Torrent, go_float_to_int, torrent_time_zoned};

/// `asString` пакета `server`: строка — как есть, остальное — "".
pub fn s_str(v: Option<&Value>) -> &str {
    match v {
        Some(Value::String(s)) => s,
        _ => "",
    }
}

/// `asInt` пакета `server`: число без дробной части, остальное — 0.
pub fn s_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .unwrap_or_else(|| go_float_to_int(n.as_f64().unwrap_or(0.0))),
        _ => 0,
    }
}

/// Поле как есть; нет поля — `null`.
pub fn raw(t: &Torrent, key: &str) -> Value {
    t.get(key).cloned().unwrap_or(Value::Null)
}

fn is_nil(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// `parseSize`: размер, если это число, иначе 0.
pub fn parse_size(t: &Torrent) -> f64 {
    match t.get("size") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `normalizeDetailURL`: адрес страницы раздачи, если он начинается с `http`, иначе `null`.
pub fn normalize_detail_url(v: Option<&Value>) -> Value {
    let s = s_str(v);
    if s.starts_with("http") {
        Value::String(s.to_string())
    } else {
        Value::Null
    }
}

/// `emptyToNil`: пустой массив и отсутствие — `null`, остальное как есть.
pub fn empty_to_nil(v: Option<&Value>) -> Value {
    match v {
        None => Value::Null,
        Some(Value::Array(a)) if a.is_empty() => Value::Null,
        Some(v) => v.clone(),
    }
}

/// `nullableField`: для клиента NUM — `null`.
pub fn nullable_field(rqnum: bool, v: Option<&Value>) -> Value {
    if rqnum { Value::Null } else { empty_to_nil(v) }
}

/// `categories`: категории Torznab по типам раздачи и описание последней.
/// В Go порядок категорий случайный (из карты); здесь — по возрастанию.
pub fn categories(t: &Torrent) -> (Vec<i64>, &'static str) {
    let mut set = std::collections::BTreeSet::new();
    let mut desc = "";
    let types: Vec<&str> = match t.get("types") {
        Some(Value::Array(a)) => a.iter().map(|x| s_str(Some(x))).collect(),
        _ => Vec::new(),
    };
    for raw in types {
        match raw {
            "movie" => {
                desc = "Movies";
                set.insert(2000);
            }
            "serial" => {
                desc = "TV";
                set.insert(5000);
            }
            "documovie" | "docuserial" => {
                desc = "TV/Documentary";
                set.insert(5080);
            }
            "tvshow" => {
                desc = "TV/Foreign";
                set.insert(5020);
                set.insert(2010);
            }
            "anime" => {
                desc = "TV/Anime";
                set.insert(5070);
            }
            _ => {}
        }
    }
    (set.into_iter().collect(), desc)
}

/// `stringsFrom`: непустые строки массива; строка — список из неё.
pub fn strings_from(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| s_str(Some(x)))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

/// `filedbTime`: время из поля записи со смещением зоны.
pub fn filedb_time(t: &Torrent, key: &str) -> (GoTime, i32) {
    torrent_time_zoned(t, key)
}

/// `toStringSliceAny`: обрезанные непустые строки; отсутствие — `None`.
pub fn to_string_slice_any(v: Option<&Value>) -> Option<Vec<String>> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(|x| s_str(Some(x)).trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        Some(other) => {
            let s = s_str(Some(other)).trim();
            (!s.is_empty()).then(|| vec![s.to_string()])
        }
    }
}

/// `enrichTorrentWithTracks`: дорожки и языки из `Data/tracks`, если их нет в записи.
pub fn enrich_with_tracks(t: &mut Torrent, db: &TracksDb) {
    if !is_nil(t.get("ffprobe")) && !is_nil(t.get("languages")) {
        return;
    }
    let magnet = s_str(t.get("magnet")).trim();
    if magnet.is_empty() {
        return;
    }
    let types = to_string_slice_any(t.get("types"));
    let Some(streams) = db.get_by_magnet(magnet, types.as_deref()) else {
        return;
    };
    if is_nil(t.get("ffprobe")) {
        let json = streams.iter().map(tracks::FfStream::to_json).collect();
        t.insert("ffprobe".into(), Value::Array(json));
    }
    if is_nil(t.get("languages")) {
        let existing = to_string_slice_any(t.get("languages")).unwrap_or_default();
        let langs = tracks::languages(&existing, &streams)
            .map(|l| Value::Array(l.into_iter().map(Value::String).collect()))
            .unwrap_or(Value::Null);
        t.insert("languages".into(), langs);
    }
}
