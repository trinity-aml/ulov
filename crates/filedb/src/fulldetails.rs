//! Вычисляемые поля записи — порт `filedb/fulldetails.go` (`UpdateFullDetails`):
//! качество, HDR, озвучки, языки, сезоны и размер в байтах. Go вызывает это из
//! `SaveBucket` для каждой записи бакета; здесь — [`crate::Db::save_bucket`].
//!
//! Осознанные отличия от Go:
//! - Порядок `voices`, `languages` и `seasons` постоянный. В Go это обход карты,
//!   и порядок от раза к разу разный. Здесь озвучки идут в порядке обнаружения
//!   (как `HashSet` в C#-оригинале: студия трекера, «Дубляж», затем как в тексте),
//!   языки — `ukr`, затем `rus`, сезоны — по возрастанию.
//! - Диапазон сезонов шире 10 000 обрезается. В Go `s1-s99999999999999999999`
//!   (переполнение `Atoi` даёт `MaxInt64`) зацикливает сохранение бакета.
//! - Озвучки ищутся по словарю целыми словами (`voicematch.rs`), как в
//!   C#-оригинале после jacred-fdb/jacred#255. Go ищет подстроку: «Интерны» и
//!   «International» дают озвучку «Интер»/«Inter» и язык `ukr`, «Снежная
//!   королева» — «Королев», «в другом мире» — «МИР», «монстры» — «НСТ».
//! - Раздача трекера одной студии (`VOICE_TRACKERS`) озвучена ею; Go знает из
//!   таких только lostfilm и hdrezka.
//! - Озвучки ищутся и в дорожках самой записи (`ffprobe` приходит с `/sync`), а
//!   Go смотрит только `Data/tracks`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::gostr;
use crate::tracks::{self, FfStream, FfTags, TracksDb};
use crate::value::{Torrent, as_string, as_string_slice, go_float_to_int};
use crate::voicematch::{is_russian, is_ukrainian, match_voices};
use crate::voices::VOICE_TRACKERS;

/// Наибольшая ширина диапазона сезонов (см. модуль).
const MAX_SEASON_SPAN: i64 = 10_000;

/// `UpdateFullDetails`: дописывает в запись вычисляемые поля. Запись без
/// `title` не трогается. Если `quality` уже есть и `_sn` не пуст, запись
/// считается обработанной: пересчитывается только `size`.
///
/// `tracks` — сведения о дорожках (`SetFFProbeLookup`): в названиях
/// аудиодорожек тоже ищутся озвучки.
pub fn update_full_details(t: &mut Torrent, tracks: Option<&TracksDb>) {
    let title = as_string(t.get("title")).into_owned();
    if title.is_empty() {
        return;
    }
    let sz = compute_size(&as_string(t.get("sizeName")));
    if sz > 0 {
        t.insert("size".into(), sz.into());
    }
    if is_processed(t) {
        return;
    }
    let title_lower = gostr::to_lower(&title);

    let quality: i64 = if title.contains("720p") {
        720
    } else if title.contains("1080p") {
        1080
    } else if RE_Q4K.is_match(&title_lower) || title.contains("2160p") {
        2160
    } else {
        480
    };
    t.insert("quality".into(), quality.into());

    let hdr = (RE_HDR.is_match(&title_lower) || RE_HDR_BIT.is_match(&title_lower))
        && !RE_SDR.is_match(&title_lower);
    t.insert("videotype".into(), if hdr { "hdr" } else { "sdr" }.into());

    let (voices, languages) = voices_and_languages(t, &title, &title_lower, tracks);
    if !voices.is_empty() {
        t.insert("voices".into(), voices.into());
    }
    if !languages.is_empty() {
        t.insert("languages".into(), languages.into());
    }

    let types = as_string_slice(t.get("types")).unwrap_or_default();
    if is_serial_type(&types) {
        let seasons = compute_seasons(&title);
        if !seasons.is_empty() {
            t.insert(
                "seasons".into(),
                Value::Array(seasons.into_iter().map(Value::from).collect()),
            );
        }
    }
}

/// Вычисляемые поля уже посчитаны, дальше меняется только `size`.
fn is_processed(t: &Torrent) -> bool {
    !matches!(t.get("quality"), None | Some(Value::Null)) && !as_string(t.get("_sn")).is_empty()
}

/// Поменяет ли [`update_full_details`] хоть что-то.
pub(crate) fn needs_details(t: &Torrent) -> bool {
    if as_string(t.get("title")).is_empty() {
        return false;
    }
    let size = compute_size(&as_string(t.get("sizeName")));
    !is_processed(t) || size > 0 && t.get("size") != Some(&size.into())
}

/// Озвучки и языки записи — заново, даже если запись обработана; остальные
/// поля не меняются (качество парсер мог взять не из названия). Нужно там, где
/// ранний выход [`update_full_details`] оставил бы прежние: `/dev/updatedetails`
/// и запись, пришедшая из `/sync` вместе с дорожками.
pub fn recompute_voices(t: &mut Torrent, tracks: Option<&TracksDb>) {
    let title = as_string(t.get("title")).into_owned();
    if title.is_empty() {
        return;
    }
    let (voices, languages) = voices_and_languages(t, &title, &gostr::to_lower(&title), tracks);
    for (key, list) in [("voices", voices), ("languages", languages)] {
        if list.is_empty() {
            t.remove(key);
        } else {
            t.insert(key.into(), list.into());
        }
    }
}

/// Озвучки и языки по названию, трекеру и названиям аудиодорожек.
fn voices_and_languages(
    t: &Torrent,
    title: &str,
    title_lower: &str,
    tracks: Option<&TracksDb>,
) -> (Vec<String>, Vec<String>) {
    let tracker_name = as_string(t.get("trackerName"));

    fn add(v: &'static str, list: &mut Vec<&'static str>) {
        if !list.contains(&v) {
            list.push(v);
        }
    }
    let mut voices = Vec::new();
    // Общие слова словаря («Мосфильм»): не озвучки, но язык по ним виден.
    let mut hidden = Vec::new();
    let mut find = |text: &str, is_title: bool, voices: &mut Vec<&'static str>| {
        for v in match_voices(text, is_title) {
            add(v.name, if v.shown { voices } else { &mut hidden });
        }
    };
    if let Some((_, studio)) = VOICE_TRACKERS
        .iter()
        .find(|(name, _)| *name == tracker_name)
    {
        add(studio, &mut voices);
    }
    if RE_DUB.is_match(title_lower) {
        add("Дубляж", &mut voices);
    }
    find(title, true, &mut voices);

    // Дорожки самой записи, иначе — `Data/tracks`: у клиента `/sync` своих
    // сведений о дорожках нет, их прислал сервер.
    let own = own_streams(t);
    let streams = match (&own, tracks) {
        (Some(own), _) => own.clone(),
        (None, Some(tracks)) => {
            let types = as_string_slice(t.get("types"));
            tracks
                .get_by_magnet(&as_string(t.get("magnet")), types.as_deref())
                .unwrap_or_default()
        }
        (None, None) => Vec::new(),
    };
    for s in &streams {
        let title = s.tags.as_ref().map_or("", |g| g.title.as_str());
        if s.codec_type != "audio" || title.is_empty() {
            continue;
        }
        find(title, false, &mut voices);
        if RE_DUB.is_match(&gostr::to_lower(title)) {
            add("Дубляж", &mut voices);
        }
    }

    let known = |is: fn(&str) -> bool| voices.iter().chain(&hidden).any(|v| is(v));
    let ukr = title_lower.contains("ukr")
        || title_lower.contains("українськ")
        || title_lower.contains("украинск")
        || tracker_name == "toloka"
        || known(is_ukrainian);
    let rus = known(is_russian);
    let mut languages: Vec<String> = [(ukr, "ukr"), (rus, "rus")]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, l)| l.to_string())
        .collect();
    // Языки своих дорожек записи сервер `/sync` уже добавил в `languages`, и
    // при пересчёте они не должны пропасть. C# добавляет их в каждый ответ.
    if let Some(own) = &own {
        languages = tracks::languages(&languages, own).unwrap_or_default();
    }
    (voices.into_iter().map(str::to_string).collect(), languages)
}

/// Дорожки самой записи (`ffprobe`); `None` — их нет или список пуст. Читаются
/// только поля, нужные озвучкам и языкам: остальные могут быть любого типа.
fn own_streams(t: &Torrent) -> Option<Vec<FfStream>> {
    let list = t.get("ffprobe")?.as_array().filter(|a| !a.is_empty())?;
    let streams = list.iter().map(|s| FfStream {
        codec_type: as_string(s.get("codec_type")).into_owned(),
        tags: s.get("tags").map(|tags| FfTags {
            title: as_string(tags.get("title")).into_owned(),
            language: as_string(tags.get("language")).into_owned(),
            ..FfTags::default()
        }),
        ..FfStream::default()
    });
    Some(streams.collect())
}

/// `computeSize`: «4.75 ГБ» → байты; МБ, ГБ и ТБ, запятая как точка.
/// Неразобранное — 0.
pub fn compute_size(size_name: &str) -> i64 {
    if size_name.trim().is_empty() {
        return 0;
    }
    let s = size_name.replace('\u{a0}', " ");
    let Some(m) = RE_SIZE_INFO.captures(&s) else {
        return 0;
    };
    let num = m[1].replace(',', ".");
    let mut size = match num.parse::<f64>() {
        Ok(v) if v.is_finite() && v != 0.0 => v,
        _ => return 0,
    };
    match gostr::to_lower(&m[2]).as_str() {
        "gb" | "гб" => size *= 1024.0,
        "tb" | "тб" => size *= 1_048_576.0,
        _ => {}
    }
    go_float_to_int(size * 1_048_576.0)
}

fn is_serial_type(types: &[String]) -> bool {
    types.iter().any(|t| {
        matches!(
            t.as_str(),
            "serial" | "multserial" | "docuserial" | "tvshow" | "anime"
        )
    })
}

/// `strconv.Atoi` по строке из цифр: переполнение — `MaxInt64`, как у Go
/// (значение при ошибке там не отбрасывается).
fn atoi_digits(s: &str) -> i64 {
    s.parse::<i64>()
        .unwrap_or(if s.is_empty() { 0 } else { i64::MAX })
}

/// `computeSeasonsUncached`. Сезоны — по возрастанию.
pub fn compute_seasons(title: &str) -> Vec<i64> {
    let mut seasons = std::collections::BTreeSet::new();
    let ti = title;
    if !RE_SEASON_CHECK.is_match(ti) {
        return Vec::new();
    }
    let range = |start: i64, end: i64, seasons: &mut std::collections::BTreeSet<i64>| {
        if start > 0 && end > start {
            let end = end.min(start.saturating_add(MAX_SEASON_SPAN));
            seasons.extend(start..=end);
        }
    };
    let pair = |re: &Regex| -> (i64, i64) {
        re.captures(ti)
            .map(|m| (atoi_digits(&m[1]), atoi_digits(&m[2])))
            .unwrap_or((0, 0))
    };
    if RE_MULTI_SEASON.is_match(ti) {
        let (start, end) = if RE_NXN.is_match(ti) {
            pair(&RE_MULTI_NXN)
        } else if RE_SEZON_WORD.is_match(ti) {
            pair(&RE_MULTI_SEZON)
        } else if RE_SNUM.is_match(ti) {
            pair(&RE_MULTI_SNUM)
        } else {
            (0, 0)
        };
        range(start, end, &mut seasons);
    }
    let one = |re: &Regex, group: usize, seasons: &mut std::collections::BTreeSet<i64>| {
        if let Some(m) = re.captures(ti) {
            let s = atoi_digits(&m[group]);
            if s > 0 {
                seasons.insert(s);
            }
        }
    };
    if RE_SEZON_WORD.is_match(ti) {
        one(&RE_ONE_SEZON, 1, &mut seasons);
    } else if RE_SEZON_COLON.is_match(ti) {
        if RE_SEZON_COLON_RANGE.is_match(ti) {
            if let Some(m) = RE_SEZON_COLON_RANGE_G.captures(ti) {
                range(atoi_digits(&m[2]), atoi_digits(&m[3]), &mut seasons);
            }
        } else {
            one(&RE_SEZON_COLON_ONE, 2, &mut seasons);
        }
    } else if RE_NXN.is_match(ti) {
        one(&RE_ONE_NXN, 1, &mut seasons);
    } else if RE_SNUM.is_match(ti) {
        one(&RE_ONE_SNUM, 1, &mut seasons);
    }
    seasons.into_iter().collect()
}

fn re(p: &str) -> Regex {
    Regex::new(p).expect("regex")
}

static RE_Q4K: LazyLock<Regex> = LazyLock::new(|| re(r"(4k|uhd)( |\]|,|$)"));
static RE_HDR: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|,| )hdr(10| |\]|,|$)"));
static RE_HDR_BIT: LazyLock<Regex> = LazyLock::new(|| re(r"(10-bit|10 bit|10-бит|10 бит|hdr10)"));
static RE_SDR: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|,| )sdr( |\]|,|$)"));
static RE_DUB: LazyLock<Regex> = LazyLock::new(|| re(r"( |x)(d|dub|дб|дуб|дубляж)(,| )"));
static RE_SIZE_INFO: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)([0-9.,]+) (Mb|МБ|GB|ГБ|TB|ТБ)"));

static RE_SEASON_CHECK: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)([0-9]+(\-[0-9]+)?x[0-9]+|сезон|s[0-9]+)"));
static RE_MULTI_SEASON: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)([0-9]+\-[0-9]+x[0-9]+|[0-9]+\-[0-9]+ сезон|s[0-9]+\-s?[0-9]+)"));
static RE_NXN: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[0-9]+x[0-9]+"));
static RE_SEZON_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[0-9]+ сезон"));
static RE_SNUM: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)s[0-9]+"));
static RE_MULTI_NXN: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)([0-9]+)\-([0-9]+)x"));
static RE_MULTI_SEZON: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)([0-9]+)\-([0-9]+) сезон"));
static RE_MULTI_SNUM: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)s([0-9]+)\-s?([0-9]+)"));
static RE_ONE_SEZON: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)([0-9]+) сезон"));
static RE_SEZON_COLON: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)сезон(ы|и)?:? [0-9]+"));
static RE_SEZON_COLON_RANGE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)сезон(ы|и)?:? [0-9]+\-[0-9]+"));
static RE_SEZON_COLON_RANGE_G: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)сезон(ы|и)?:? ([0-9]+)\-([0-9]+)"));
static RE_SEZON_COLON_ONE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)сезон(ы|и)?:? ([0-9]+)"));
static RE_ONE_NXN: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)([0-9]+)x"));
static RE_ONE_SNUM: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)s([0-9]+)"));

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(v: Value) -> Torrent {
        let mut t = v.as_object().unwrap().clone();
        update_full_details(&mut t, None);
        t
    }

    /// `needs_details` отвечает «да» ровно тогда, когда `update_full_details` что-то
    /// меняет: иначе поле не посчитается или запись скопируется зря.
    #[test]
    fn needs_details_tells_what_update_does() {
        let done = |more: Value| {
            let mut t = json!({"title": "А", "quality": 720, "_sn": "а"});
            t.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            t
        };
        for (row, needs) in [
            (json!({"sizeName": "1 GB"}), false),
            (json!({"title": "", "sizeName": "1 GB"}), false),
            (json!({"title": "А"}), true),
            (json!({"title": "А", "quality": 720}), true),
            (json!({"title": "А", "quality": null, "_sn": "а"}), true),
            (done(json!({})), false),
            (done(json!({"size": 5})), false),
            (done(json!({"sizeName": "1 GB"})), true),
            (done(json!({"sizeName": "1 GB", "size": 5})), true),
            (
                done(json!({"sizeName": "1 GB", "size": 1_073_741_824})),
                false,
            ),
            (done(json!({"sizeName": "?", "size": 5})), false),
        ] {
            let before = row.as_object().unwrap();
            assert_eq!(needs_details(before), needs, "{row}");
            assert_eq!(run(row.clone()) != *before, needs, "{row}");
        }
    }

    #[test]
    fn size_units_and_separators() {
        assert_eq!(compute_size("4.75 ГБ"), 5_100_273_664);
        assert_eq!(compute_size("1,5\u{a0}GB"), 1_610_612_736);
        assert_eq!(compute_size("700 MB"), 734_003_200);
        assert_eq!(compute_size("2 TB"), 2_199_023_255_552);
        assert_eq!(compute_size("500 KB"), 0);
        assert_eq!(compute_size("1.2.3 GB"), 0);
        assert_eq!(compute_size(""), 0);
    }

    #[test]
    fn processed_record_only_gets_size() {
        let t = run(json!({"title": "X 1080p", "quality": 480, "_sn": "x", "sizeName": "1 GB"}));
        assert_eq!(t["quality"], json!(480));
        assert_eq!(t["size"], json!(1_073_741_824i64));
        assert!(!t.contains_key("videotype"));
    }

    fn lists(t: &Torrent) -> [Value; 2] {
        ["voices", "languages"].map(|k| t.get(k).cloned().unwrap_or(json!([])))
    }

    /// Озвучки и языки названия (раздача rutor).
    fn of_title(title: &str) -> [Value; 2] {
        lists(&run(
            json!({"title": title, "trackerName": "rutor", "types": ["movie"]}),
        ))
    }

    /// Озвучки и языки дорожек самой записи; в названии озвучек нет.
    fn of_tracks(titles: &[&str]) -> [Value; 2] {
        lists(&run(json!({
            "title": "Дюна / Dune: Part One (2021) WEB-DL 1080p",
            "trackerName": "rutor",
            "types": ["movie"],
            "ffprobe": titles
                .iter()
                .map(|t| json!({"codec_type": "audio", "tags": {"title": t}}))
                .collect::<Vec<_>>(),
        })))
    }

    /// Студия трекера, «Дубляж», затем — как в названии и в дорожках.
    #[test]
    fn voices_keep_discovery_order() {
        let t = run(json!({
            "title": "Фильм (2020) BDRip Сербин, Дубляж, Гоблин, Сербин",
            "trackerName": "lostfilm",
            "ffprobe": [
                {"codec_type": "audio", "tags": {"title": "MVO Amedia"}},
                {"codec_type": "audio", "tags": {"title": "MVO LostFilm"}},
                {"codec_type": "audio", "tags": {"title": "MVO AlexFilm"}},
            ],
        }));
        assert_eq!(
            t["voices"],
            json!([
                "LostFilm",
                "Дубляж",
                "Ю. Сербин",
                "Д. Пучков",
                "Amedia",
                "AlexFilm"
            ])
        );
        assert_eq!(t["languages"], json!(["rus"]));
    }

    /// Случаи `FileDBVoicesTests.cs` C#-оригинала (#251 и #255) и свои: что
    /// находится в названии раздачи.
    #[test]
    fn voices_of_a_release_title() {
        for (title, voices, languages) in [
            // Озвучка внутри длинного слова — не озвучка (Go находит подстроку).
            (
                "Интерстеллар / Interstellar (2014) BDRip 1080p",
                &[][..],
                &[][..],
            ),
            (
                "Интерны / Сезон: 1 / Серии: 1-20 из 20 [2010, комедия, HDTVRip]",
                &[],
                &[],
            ),
            (
                "Люди в черном: Интернэшнл / Men in Black International (2019) WEB-DLRip",
                &[],
                &[],
            ),
            ("Снежная королева / The Snow Queen (2012) BDRip", &[], &[]),
            (
                "Гарри Поттер и Тайная комната (2002) Chamber of Secrets",
                &[],
                &[],
            ),
            ("Бернштейн (2023) Bernstein WEB-DL", &[], &[]),
            ("Фильм (2020) WEB-DL | Novamedia", &["Novamedia"], &["rus"]),
            // Цифра и буква рядом — то же слово, в любом регистре. До словаря
            // (#251) строчная перед заглавной была границей.
            ("Фильм (2020) WEB-DL | Inter2", &[], &[]),
            ("Фильм (2020) WEB-DL | 2Inter", &[], &[]),
            ("Фильм (2020) WEB-DL | Inter２", &[], &[]),
            ("Фильм (2020) WEB-DL | xKerob", &[], &[]),
            // Целое слово: рядом со знаками, в конце, второе вхождение.
            (
                "Друзья / Friends (1994) WEB-DL 1080p | Inter | LostFilm",
                &["Інтер", "LostFilm"],
                &["ukr", "rus"],
            ),
            (
                "Друзья / Friends (1994) WEB-DL 1080p | Inter, 1+1, Original",
                &["Інтер", "1+1"],
                &["ukr"],
            ),
            (
                "Друзья / Friends (1994) WEB-DL 1080p [Inter]",
                &["Інтер"],
                &["ukr"],
            ),
            (
                "Друзья / Friends (1994) WEB-DL «Inter».",
                &["Інтер"],
                &["ukr"],
            ),
            (
                "Интерстеллар / Interstellar (2014) BDRip | Inter",
                &["Інтер"],
                &["ukr"],
            ),
            // Одно имя у всех написаний.
            (
                "Друзья / Friends (1994) WEB-DL 1080p | Интер",
                &["Інтер"],
                &["ukr"],
            ),
            (
                "Друзья / Friends (1994) WEB-DL 1080p | Інтер",
                &["Інтер"],
                &["ukr"],
            ),
            (
                "Ведьмак (1 сезон: 1-8 серии из 8) / The Witcher / 2019 / ЛМ (KerobTV) / WEBRip",
                &["Kerob"],
                &["rus"],
            ),
            (
                "Доктор Хаус / House M.D. (2004) BDRip | FoxLife",
                &["Fox Life"],
                &[],
            ),
            (
                "Ковбой Бибоп / Cowboy Bebop (1998) BDRip | АП (Сербин)",
                &["Ю. Сербин"],
                &["rus"],
            ),
            (
                "Атака титанов / Shingeki no Kyojin (2013) WEBRip | Studio Band",
                &["Студийная Банда"],
                &[],
            ),
            (
                "Острые козырьки / Peaky Blinders (2013) HDTVRip | Ozz.tv",
                &["Ozz"],
                &["rus"],
            ),
            // Имя из нескольких слов и самое длинное из подходящих.
            (
                "Наруто / Naruto [TV] [220 из 220] (Parovoz Production) WEBRip",
                &["Parovoz Production"],
                &["rus"],
            ),
            (
                "Во все тяжкие / Breaking Bad / Сезон: 2 [2009, США, драма, BDRip 1080p] Dub (Selena International) + MVO (Amedia)",
                &["Дубляж", "Selena International", "Amedia"],
                &["rus"],
            ),
            // До года — название и режиссёр, кроме ведущих скобок.
            (
                "Белорусский вокзал (Андрей Смирнов) [1971, драма, BDRip]",
                &[],
                &[],
            ),
            (
                "Сваты / Сезон: 7 / Серии: 1-9 из 9 (Андрей Яковлев) [2021, Украина, комедия, WEBRip]",
                &[],
                &[],
            ),
            ("Ворон / The Crow (1994) BDRip 1080p", &[], &[]),
            (
                "[AniLibria] Магическая битва / Jujutsu Kaisen [TV] (2020) WEBRip 1080p",
                &["AniLibria"],
                &["rus"],
            ),
            (
                " [AniLibria] Магическая битва / Jujutsu Kaisen [TV] (2020) WEBRip 1080p",
                &["AniLibria"],
                &["rus"],
            ),
            // Общее слово — не озвучка, но язык по нему виден.
            (
                "Джокер / Joker (2019) BDRip от Twister & ExKinoRay | Лицензия",
                &[],
                &["rus"],
            ),
            (
                "Иван Васильевич меняет профессию (Леонид Гайдай) [1973, комедия, BDRip] Мосфильм",
                &[],
                &["rus"],
            ),
            (
                "Джокер / Joker (2019) BDRip | Русский дубляж",
                &[],
                &["rus"],
            ),
            // Источник рипа, канал и издатель — не студия.
            (
                "Таксист / Taxi Driver (1976) WEB-DL 1080p | IVI | Kinopoisk HD",
                &[],
                &[],
            ),
            (
                "Трансформеры / Transformers (2007) WEB-DL 1080p | OKKO",
                &[],
                &[],
            ),
            (
                "Трансформеры / Transformers (2007) WEB-DL 1080p | Megogo",
                &[],
                &[],
            ),
            (
                "Mushoku Tensei III / Реинкарнация безработного [ТВ-3] (14 из 14) Complete [1080p]",
                &[],
                &[],
            ),
            ("Ну, погоди! (1969) DVDRip | Karusel", &[], &["rus"]),
            ("Сваты (2008) DVDRip | Domashniy", &[], &[]),
            (
                "Ирония судьбы (Эльдар Рязанов) [1976, комедия, DVDRemux] Издание Крупный План/Lizard Digital Video",
                &[],
                &[],
            ),
            // Скрыто только слово «Нота»: «Студия Нота» — студия.
            (
                "Друзья / Friends (1994) DVDRip | MVO (Студия Нота)",
                &["Нота"],
                &["rus"],
            ),
            // Точное написание: «DEEP», но не «Deep»; у «ТЕТ» их три.
            (
                "Монолог фармацевта / Kusuriya no Hitorigoto / 2023 / ДБ (DEEP), 2 x ЛМ, СТ / WEB-DL (1080p)",
                &["Дубляж", "DEEP"],
                &[],
            ),
            ("Глубина / The Deep (2012) Deep Blue BDRip", &[], &[]),
            (
                "Друзья / Friends (1994) WEB-DL 1080p | ТеТ",
                &["ТЕТ"],
                &["ukr"],
            ),
            (
                "Друзья / Friends (1994) WEB-DL 1080p | ТЕТ",
                &["ТЕТ"],
                &["ukr"],
            ),
            (
                "Друзья / Friends (1994) WEB-DL 1080p | TET",
                &["ТЕТ"],
                &["ukr"],
            ),
            ("Друзья / Friends (1994) WEB-DL 1080p | Тет", &[], &[]),
            // Плюс сразу за именем — его часть.
            (
                "Индиана Джонс / Raiders of the Lost Ark (1981) BDRip | MVO (НТВ+)",
                &["НТВ+"],
                &[],
            ),
        ] {
            assert_eq!(
                of_title(title),
                [json!(voices), json!(languages)],
                "{title}"
            );
        }
    }

    /// То же для названий аудиодорожек.
    #[test]
    fn voices_of_audio_tracks() {
        for (track, voices, languages) in [
            ("MVO Inter", &["Інтер"][..], &["ukr"][..]),
            ("Dub Интерфильм", &["Интер Фильм"], &[]),
            ("Dub | Пифагор", &["Пифагор"], &["rus"]),
            // Студии, которых нет в списках jacred-go, и их языки.
            ("DUB | Мосфильм-Мастер", &["Мосфильм-Мастер"], &["rus"]),
            ("DUB AC3 (Mosfilm-Master)", &["Мосфильм-Мастер"], &["rus"]),
            ("MVO | Робота голосом", &["Робота Голосом"], &["ukr"]),
            ("MVO | 15K3 для MGG", &["15КЗ", "Megogo"], &["ukr"]),
            ("MVO | Інтер-фільм", &["Інтер-фільм"], &["rus"]),
            ("MVO [Syncmer]", &["Syncmer"], &[]),
            (
                "Dub | Cinema Tone Production",
                &["Cinema Tone Production"],
                &[],
            ),
            // Другие написания и имена людей.
            ("MVO CTC", &["СТС"], &["rus"]),
            ("DVO - KOLOBOK", &["Колобок"], &["rus"]),
            (
                "DUB (Видео Продакшн / iTunes)",
                &["Видеопродакшн"],
                &["rus"],
            ),
            ("AVO Anton Alekseev", &["А. Алексеев"], &["rus"]),
            ("AVO [kyberpunk]", &["М. Яроцкий"], &["rus"]),
            ("Dub, Iyuno-SDI Group", &["SDI Media"], &["rus"]),
            ("AVO V.Popov", &["А. Попов"], &["rus"]),
            ("AVO Алексей Попов", &["А. Попов"], &["rus"]),
            ("VO Егор Хрусталёв", &["М. Латышев"], &["rus"]),
            ("VO Solod", &["Е. Солодухин"], &["rus"]),
            ("MVO Neoclassica", &["Неоклассика"], &["rus"]),
            ("VO Петербуржец", &["В. Козлов"], &["rus"]),
            ("VO Владимир Козлов", &["В. Козлов"], &["rus"]),
            ("VO Сергей Козлов", &["С. Козлов"], &["rus"]),
            ("VO Козлов", &["Козлов"], &["rus"]),
            // Союз читается как инициал: ключ «И. Королёва» — «и королева».
            (
                "DVO, Гланц и Королёва",
                &["П. Гланц", "И. Королёва"],
                &["rus"],
            ),
            // Канал и онлайн-кинотеатр в дорожке — студия.
            ("MVO (Карусель)", &["Карусель"], &["rus"]),
            ("MVO Karusel", &["Карусель"], &["rus"]),
            ("Дубляж IVI", &["IVI"], &[]),
            ("AniLibria (Dejz, Lupin)", &["AniLibria"], &["rus"]),
            ("MVO (OKKO)", &["Okko"], &[]),
            ("UKR (Новий)", &["Новий Канал"], &["ukr"]),
            ("Ukrainian | MVO | ТК \"ДІМ\"", &["Дім"], &["ukr"]),
            ("MVO Россия", &["Россия"], &[]),
            ("MVO ТНТ", &["ТНТ"], &["rus"]),
            ("Original (Пифагор)", &["Пифагор"], &["rus"]),
            // …а у оригинальной дорожки — её источник.
            ("Original AC3 (IVI)", &[], &[]),
            ("Original E-AC3 (KinoPoisk HD)", &[], &[]),
            (" Оригинал | KinoPoisk HD", &[], &[]),
            ("Оригінал (OKKO)", &[], &[]),
            ("Original EAC3 (OKKO)", &[], &[]),
            // Слова и источники дорожки — не студии.
            ("Ukrainian | новий переклад", &[], &[]),
            ("Студія \"Медіа Дім \"РАВА\"\"", &[], &[]),
            ("Dub, BD CEE", &[], &[]),
            ("BD USA Paramount Pictures", &[], &[]),
            ("TNT Sports", &[], &[]),
            // Актёр с фамилией переводчика — в списке общих фраз.
            ("MVO СТС со вставками В. Котова", &["СТС"], &["rus"]),
            (
                "MVO FocusStudio (Михаил Хрусталев, Анна Ветрова)",
                &["FocusStudio"],
                &["rus"],
            ),
            ("DVO НТВ+ (Александр Котов)", &["НТВ+"], &[]),
            ("MVO РТР (Всеволод Кузнецов)", &["РТР"], &["rus"]),
        ] {
            assert_eq!(
                of_tracks(&[track]),
                [json!(voices), json!(languages)],
                "{track}"
            );
        }
        // «й» двумя рунами — то же имя.
        let titles = [
            "AVO [А.Карповскии\u{306}]",
            "MVO НеЗупиняи\u{306}Продакшн",
            "MVO НеЗупиняйПродакшн",
        ];
        assert_eq!(
            of_tracks(&titles)[0],
            json!(["А. Карповский", "НеЗупиняйПродакшн"])
        );
    }

    /// «Дубляж» и язык по словам самого названия — как у Go.
    #[test]
    fn dub_marks_and_language_words() {
        assert_eq!(
            of_title("Фильм (2020) x dub 1080p"),
            [json!(["Дубляж"]), json!([])]
        );
        assert_eq!(of_tracks(&["AC3 dub 5.1"])[0], json!(["Дубляж"]));
        assert_eq!(of_tracks(&["AC3 5.1 dub"])[0], json!([]));
        for title in ["Фильм (2020) UKR", "Фільм українською", "Украинский"]
        {
            assert_eq!(of_title(title)[1], json!(["ukr"]), "{title}");
        }
        let t = run(json!({"title": "Фільм (2020)", "trackerName": "toloka"}));
        assert_eq!(lists(&t), [json!([]), json!(["ukr"])]);
    }

    /// Раздача трекера одной студии озвучена ею; язык — если студия есть в
    /// списках языков.
    #[test]
    fn a_studio_tracker_gives_its_voice() {
        let cases = [
            ("lostfilm", "LostFilm", true),
            ("hdrezka", "HDRezka", false),
            ("baibako", "BaibaKo", false),
            ("rudub", "RuDub", true),
            ("anidub", "AniDUB", true),
            ("anistar", "AniStar", true),
            ("aniliberty", "AniLiberty", true),
            ("leproduction", "LE-Production", false),
        ];
        assert_eq!(VOICE_TRACKERS.len(), cases.len());
        for (tracker, studio, rus) in cases {
            let t = run(json!({"title": "Рик и Морти (2013) 1080p", "trackerName": tracker}));
            let languages = if rus { json!(["rus"]) } else { json!([]) };
            assert_eq!(lists(&t), [json!([studio]), languages], "{tracker}");
        }
    }

    /// Дорожки: свои у записи, иначе из `Data/tracks`; только звуковые.
    #[test]
    fn own_tracks_come_before_the_tracks_database() {
        const HASH: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tracks").join(&HASH[..2]);
        std::fs::create_dir_all(path.join(&HASH[2..3])).unwrap();
        let body = json!({"streams": [
            {"codec_type": "video", "tags": {"title": "Kerob"}},
            {"codec_type": "audio", "tags": {"title": "MVO Inter", "language": "fre"}},
            {"codec_type": "audio"},
        ]});
        std::fs::write(path.join(&HASH[2..3]).join(&HASH[3..]), body.to_string()).unwrap();
        let tracks = TracksDb::new(dir.path());
        assert_eq!(tracks.load().unwrap(), 1);
        let full = |ffprobe: Value| {
            let mut t = json!({
                "title": "Интерстеллар / Interstellar (2014) BDRip 1080p",
                "trackerName": "rutor",
                "types": ["movie"],
                "magnet": format!("magnet:?xt=urn:btih:{HASH}"),
                "ffprobe": ffprobe,
            });
            let t = t.as_object_mut().unwrap();
            update_full_details(t, Some(&tracks));
            lists(t)
        };
        // Язык дорожек из `Data/tracks` ответы добавляют сами.
        for none in [Value::Null, json!([]), json!("x")] {
            assert_eq!(full(none), [json!(["Інтер"]), json!(["ukr"])]);
        }
        assert_eq!(
            full(json!([
                {"codec_type": "audio", "tags": {"title": "Dub | Пифагор", "language": " UKR "}},
                {"codec_type": "subtitle", "tags": {"title": "Kerob", "language": "fre"}},
                {"codec_type": "audio", "tags": {"language": "eng"}},
                {"codec_type": "audio", "index": "0", "tags": null},
                null,
            ])),
            [json!(["Пифагор"]), json!(["eng", "rus", "ukr"])]
        );
        // Дорожка есть, но названия у неё нет: в `Data/tracks` не смотрим.
        assert_eq!(
            full(json!([{"codec_type": "audio"}])),
            [json!([]), json!([])]
        );
    }

    #[test]
    fn recompute_touches_voices_and_languages_only() {
        let mut t = json!({
            "title": "Матрица (1999) 2160p | Гоблин", "trackerName": "rutor", "quality": 720,
            "_sn": "матрица", "sizeName": "1 GB", "voices": ["МИР"], "languages": ["ukr"],
        });
        let t = t.as_object_mut().unwrap();
        let mut want = t.clone();
        recompute_voices(t, None);
        want.insert("voices".into(), json!(["Д. Пучков"]));
        want.insert("languages".into(), json!(["rus"]));
        assert_eq!(*t, want);
        // Ничего не нашлось — старые списки уходят.
        t.insert("title".into(), json!("Матрица (1999)"));
        want.insert("title".into(), json!("Матрица (1999)"));
        want.remove("voices");
        want.remove("languages");
        recompute_voices(t, None);
        assert_eq!(*t, want);
        // Без названия запись не трогается, как в `update_full_details`.
        let mut t = json!({"voices": ["МИР"], "trackerName": "rudub"});
        let before = t.clone();
        recompute_voices(t.as_object_mut().unwrap(), None);
        assert_eq!(t, before);
    }

    #[test]
    fn huge_season_range_is_bounded() {
        let s = compute_seasons("s1-s99999999999999999999");
        assert_eq!(s.len() as i64, MAX_SEASON_SPAN + 1);
    }
}
