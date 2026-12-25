//! Слияние записи парсера с записью из бакета — порт `filedb/merge.go`
//! (`MergeTorrent`) и `filedb/iddedup.go` (`FindByTrackerID`).
//!
//! «Тихие» изменения (`sid`, `pir`, `createTime`) не трогают `updateTime`:
//! иначе каждое изменение числа сидов расходилось бы клиентам `/sync`.

use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::Value;

use crate::gotime::{self, GoTime};
use crate::keys::search_name;
use crate::value::{Bucket, Torrent, as_int, as_string, as_string_slice};

/// Итог [`merge_torrent`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MergeResult {
    /// Запись после слияния. `None` — новая запись без magnet или без типов:
    /// сохранять нечего.
    pub torrent: Option<Arc<Torrent>>,
    /// Что-то изменилось (или запись новая).
    pub changed: bool,
    pub is_new: bool,
    /// Изменились название, типы, размер или трекер: вычисляемые поля сняты,
    /// и [`crate::update_full_details`] посчитает их заново.
    pub needs_full: bool,
    /// `updateTime` выставлено в «сейчас».
    pub time_updated: bool,
}

/// `MergeTorrent`: `existing` — запись из бакета (`None` — её нет или там
/// `null`), `incoming` — запись парсера. Существующая запись меняется на
/// месте и возвращается в [`MergeResult::torrent`], даже если изменений нет:
/// в Go это та же карта из бакета, и, например, `types` в ней заменяется всегда.
/// Другие копии бакета, которым принадлежит та же запись, остаются прежними.
pub fn merge_torrent(
    existing: Option<Arc<Torrent>>,
    incoming: &Torrent,
    tracks_attempt: i64,
) -> MergeResult {
    match existing {
        None => merge_new(incoming),
        Some(t) => merge_existing(t, incoming, tracks_attempt),
    }
}

fn s(t: &Torrent, k: &str) -> String {
    as_string(t.get(k)).into_owned()
}

fn merge_new(incoming: &Torrent) -> MergeResult {
    let magnet = s(incoming, "magnet");
    let types = as_string_slice(incoming.get("types")).unwrap_or_default();
    if magnet.trim().is_empty() || types.is_empty() {
        return MergeResult::default();
    }
    let mut t: Torrent = incoming
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut name = s(&t, "name").trim().to_string();
    let mut original = s(&t, "originalname").trim().to_string();
    let title = s(&t, "title").trim().to_string();
    if name.is_empty() {
        if !title.is_empty() {
            name = title.clone();
        }
        t.insert("name".into(), name.clone().into());
    }
    if original.is_empty() {
        if !name.is_empty() {
            original = name.clone();
        } else if !title.is_empty() {
            original = title.clone();
        }
        t.insert("originalname".into(), original.clone().into());
    }
    t.insert(
        "_sn".into(),
        search_name_with_fallback(&[&name, &title]).into(),
    );
    t.insert(
        "_so".into(),
        search_name_with_fallback(&[&original, &name, &title]).into(),
    );
    MergeResult {
        torrent: Some(Arc::new(t)),
        changed: true,
        is_new: true,
        needs_full: true,
        time_updated: true,
    }
}

#[derive(Default)]
struct Flags {
    changed: bool,
    full: bool,
    time: bool,
}

impl Flags {
    /// `upt(uptfull, updatetime)`.
    fn upt(&mut self, t: &mut Torrent, full: bool, time: bool) {
        self.changed = true;
        if time {
            t.insert(
                "updateTime".into(),
                gotime::format_rfc3339_nano(GoTime::now()).into(),
            );
            t.insert("ffprobe_tryingdata".into(), 0.into());
            self.time = true;
        }
        if full {
            self.full = true;
        }
    }
}

fn merge_existing(
    mut record: Arc<Torrent>,
    incoming: &Torrent,
    tracks_attempt: i64,
) -> MergeResult {
    let t = Arc::make_mut(&mut record);
    let mut f = Flags::default();

    if let Some(in_types) = as_string_slice(incoming.get("types")).filter(|v| !v.is_empty()) {
        let ex_types = as_string_slice(t.get("types")).unwrap_or_default();
        if ex_types.is_empty() {
            t.insert("types".into(), incoming["types"].clone());
            f.upt(t, true, true);
        } else {
            if in_types
                .iter()
                .any(|ty| !ty.is_empty() && !ex_types.contains(ty))
            {
                f.upt(t, true, true);
            }
            t.insert("types".into(), incoming["types"].clone());
        }
    }

    for key in ["trackerName", "title"] {
        let v = s(incoming, key);
        if !v.is_empty() && v != s(t, key) {
            t.insert(key.into(), v.into());
            f.upt(t, true, true);
        }
    }

    let in_create = parse_time_field(incoming.get("createTime"));
    let ex_create = parse_time_field(t.get("createTime"));
    if !in_create.is_zero() && in_create > ex_create {
        t.insert(
            "createTime".into(),
            gotime::format_rfc3339_nano(in_create).into(),
        );
        f.upt(t, false, false);
    }

    let magnet = s(incoming, "magnet").trim().to_string();
    if !magnet.is_empty() && magnet != s(t, "magnet") {
        t.insert("ffprobe_tryingdata".into(), 0.into());
        t.insert("magnet".into(), magnet.into());
        f.upt(t, false, true);
    }

    let in_sid = as_int(incoming.get("sid"));
    let ex_sid = as_int(t.get("sid"));
    if in_sid != ex_sid {
        if ex_sid == 0
            && in_sid >= 2
            && as_int(t.get("ffprobe_tryingdata")) >= tracks_attempt
            && tracks_attempt > 0
        {
            t.insert("ffprobe_tryingdata".into(), 0.into());
        }
        t.insert("sid".into(), in_sid.into());
        f.upt(t, false, false);
    }
    let pir = as_int(incoming.get("pir"));
    if pir != as_int(t.get("pir")) {
        t.insert("pir".into(), pir.into());
        f.upt(t, false, false);
    }

    let size_name = s(incoming, "sizeName").trim().to_string();
    if !size_name.is_empty() && size_name != s(t, "sizeName") {
        t.insert("sizeName".into(), size_name.into());
        f.upt(t, true, true);
    }

    let in_name = s(incoming, "name").trim().to_string();
    let ex_name = s(t, "name").trim().to_string();
    if !in_name.is_empty() && in_name != ex_name {
        t.insert("_sn".into(), search_name(&in_name).into());
        t.insert("name".into(), in_name.into());
        f.upt(t, false, true);
    } else if ex_name.is_empty() {
        let mut fallback = s(incoming, "title").trim().to_string();
        if fallback.is_empty() {
            fallback = s(t, "title").trim().to_string();
        }
        if !fallback.is_empty() {
            t.insert("_sn".into(), search_name(&fallback).into());
            t.insert("name".into(), fallback.into());
            f.upt(t, false, true);
        }
    }
    if s(t, "_sn").trim().is_empty() {
        let sn = search_name_with_fallback(&[&s(t, "name"), &s(t, "title")]);
        if !sn.is_empty() {
            t.insert("_sn".into(), sn.into());
            f.upt(t, false, true);
        }
    }

    let in_orig = s(incoming, "originalname").trim().to_string();
    let ex_orig = s(t, "originalname").trim().to_string();
    if !in_orig.is_empty() && in_orig != ex_orig {
        t.insert("_so".into(), search_name(&in_orig).into());
        t.insert("originalname".into(), in_orig.into());
        f.upt(t, false, true);
    } else if ex_orig.is_empty() {
        let mut fallback = s(t, "name").trim().to_string();
        if fallback.is_empty() {
            fallback = s(incoming, "title").trim().to_string();
        }
        if !fallback.is_empty() {
            t.insert("_so".into(), search_name(&fallback).into());
            t.insert("originalname".into(), fallback.into());
            f.upt(t, false, true);
        }
    }
    if s(t, "_so").trim().is_empty() {
        let so = search_name_with_fallback(&[&s(t, "originalname"), &s(t, "name"), &s(t, "title")]);
        if !so.is_empty() {
            t.insert("_so".into(), so.into());
            f.upt(t, false, true);
        }
    }

    let relased = as_int(incoming.get("relased"));
    if relased > 0 && relased != as_int(t.get("relased")) {
        t.insert("relased".into(), relased.into());
        f.upt(t, false, true);
    }

    let url = s(incoming, "url");
    if !url.is_empty() && url != s(t, "url") {
        t.insert("url".into(), url.into());
        f.upt(t, false, true);
    }

    if f.full {
        for k in [
            "quality",
            "videotype",
            "voices",
            "languages",
            "seasons",
            "size",
        ] {
            t.remove(k);
        }
    }
    MergeResult {
        torrent: Some(record),
        changed: f.changed,
        is_new: false,
        needs_full: f.full,
        time_updated: f.time,
    }
}

/// `searchNameWithFallback`: поисковое имя первого значения, у которого оно не пусто.
fn search_name_with_fallback(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(search_name)
        .find(|sn| !sn.is_empty())
        .unwrap_or_default()
}

/// `parseTimeField`: строка RFC 3339 с зоной; иначе нулевое время Go.
fn parse_time_field(v: Option<&Value>) -> GoTime {
    match v {
        None | Some(Value::Null) => gotime::ZERO,
        Some(v) => {
            let s = as_string(Some(v));
            let s = s.trim();
            if s.is_empty() {
                return gotime::ZERO;
            }
            gotime::parse_rfc3339_strict(s).unwrap_or(gotime::ZERO)
        }
    }
}

// ---------------------------------------------------------------- iddedup

static RUTOR_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/torrent/([0-9]+)").unwrap());
static TORRENTBY_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://[^/]+/([0-9]+)/").unwrap());
static TORRENTBY_ID2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/([0-9]+)/").unwrap());
static SELEZEN_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/relizy-ot-selezen/([0-9]+)-").unwrap());

/// `GetTorrentIDFromURL`: номер раздачи из адреса для трекеров, у которых он
/// переживает смену адреса (rutor, torrentby, megapeer, selezen). Иначе 0.
pub fn torrent_id_from_url(tracker: &str, url: &str) -> i64 {
    if url.is_empty() {
        return 0;
    }
    let first = |res: &[&Regex]| {
        res.iter()
            .find_map(|re| re.captures(url))
            .map_or(0, |m| atoid(&m[1]))
    };
    match tracker {
        "rutor" | "megapeer" => first(&[&RUTOR_ID]),
        "torrentby" => first(&[&TORRENTBY_ID, &TORRENTBY_ID2]),
        "selezen" => first(&[&SELEZEN_ID]),
        _ => 0,
    }
}

/// `atoid`: начальные цифры; переполнение заворачивается, как `int` в Go.
fn atoid(s: &str) -> i64 {
    s.bytes().take_while(u8::is_ascii_digit).fold(0i64, |n, c| {
        n.wrapping_mul(10).wrapping_add(i64::from(c - b'0'))
    })
}

/// `FindByTrackerID`: адрес записи того же трекера с тем же номером раздачи.
/// В Go — первая попавшаяся при обходе карты; здесь — первая по адресу.
pub fn find_by_tracker_id(bucket: &Bucket, tracker: &str, new_url: &str) -> Option<String> {
    let id = torrent_id_from_url(tracker, new_url);
    if id == 0 {
        return None;
    }
    bucket
        .iter()
        .find(|(url, t)| {
            let name = t.as_ref().map(|t| s(t, "trackerName")).unwrap_or_default();
            name == tracker && torrent_id_from_url(tracker, url) == id
        })
        .map(|(url, _)| url.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Torrent {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn new_without_magnet_or_types_is_dropped() {
        let r = merge_torrent(None, &obj(json!({"types": ["movie"]})), 5);
        assert_eq!(r, MergeResult::default());
        let r = merge_torrent(None, &obj(json!({"magnet": "m"})), 5);
        assert!(!r.changed);
    }

    #[test]
    fn quiet_fields_do_not_touch_update_time() {
        let ex = obj(json!({"types": ["movie"], "title": "A", "sid": 1, "pir": 1,
            "name": "a", "_sn": "a", "originalname": "a", "_so": "a", "updateTime": "x"}));
        let r = merge_torrent(
            Some(ex.into()),
            &obj(json!({"types": ["movie"], "sid": 5, "pir": 2})),
            5,
        );
        assert!(r.changed && !r.time_updated && !r.needs_full);
        let t = r.torrent.unwrap();
        assert_eq!(t["updateTime"], json!("x"));
        assert_eq!(t["sid"], json!(5));
    }

    #[test]
    fn ids_survive_url_changes() {
        assert_eq!(
            torrent_id_from_url("rutor", "http://rutor.is/torrent/123/x"),
            123
        );
        assert_eq!(
            torrent_id_from_url("torrentby", "https://torrent.by/77/slug/"),
            77
        );
        assert_eq!(
            torrent_id_from_url("anibelka", "https://a/viewtopic.php?t=1"),
            0
        );
        let mut b = Bucket::new();
        b.insert(
            "http://old/torrent/9/a".into(),
            Some(obj(json!({"trackerName": "rutor"})).into()),
        );
        assert_eq!(
            find_by_tracker_id(&b, "rutor", "http://new/torrent/9/b").as_deref(),
            Some("http://old/torrent/9/a")
        );
        assert_eq!(
            find_by_tracker_id(&b, "megapeer", "http://new/torrent/9/b"),
            None
        );
    }
}
