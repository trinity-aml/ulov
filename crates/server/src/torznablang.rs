//! Значения атрибута Torznab `language` — английские названия языков, по
//! одному на атрибут, как у Jackett. Порт `TorznabLanguages.cs` из C#-jacred
//! (jacred-fdb/jacred, #250).
//!
//! Осознанное отличие от jacred-go: Go отдаёт коды (`rus`, `ukr`, `eng`), а
//! Radarr и Sonarr сопоставляют атрибут только с английским названием языка
//! (без учёта регистра), и коды молча пропускают.

use std::collections::HashMap;
use std::sync::LazyLock;

use ulov_filedb::gostr::to_lower;

/// ISO 639-1 и обе формы ISO 639-2 (библиографическая и терминологическая) →
/// английское название; строчное название тоже годится как код.
const NAMES: &[(&str, &str)] = &[
    ("Russian", "ru rus"),
    ("Ukrainian", "uk ukr"),
    ("English", "en eng"),
    ("Japanese", "ja jpn"),
    ("Chinese", "zh chi zho"),
    ("Korean", "ko kor"),
    ("German", "de ger deu"),
    ("French", "fr fre fra"),
    ("Spanish", "es spa"),
    ("Italian", "it ita"),
    ("Portuguese", "pt por"),
    ("Polish", "pl pol"),
    ("Czech", "cs cze ces"),
    ("Slovak", "sk slo slk"),
    ("Hungarian", "hu hun"),
    ("Dutch", "nl dut nld"),
    ("Greek", "el gre ell"),
    ("Romanian", "ro rum ron"),
    ("Persian", "fa per fas"),
    ("Turkish", "tr tur"),
    ("Hebrew", "he iw heb"),
    ("Arabic", "ar ara"),
    ("Hindi", "hi hin"),
    ("Thai", "th tha"),
    ("Vietnamese", "vi vie"),
    ("Swedish", "sv swe"),
    ("Norwegian", "no nor nb nob nn nno"),
    ("Danish", "da dan"),
    ("Finnish", "fi fin"),
    ("Icelandic", "is ice isl"),
    ("Estonian", "et est"),
    ("Latvian", "lv lav"),
    ("Lithuanian", "lt lit"),
    ("Bulgarian", "bg bul"),
    ("Serbian", "sr srp"),
    ("Croatian", "hr hrv"),
    ("Bosnian", "bs bos"),
    ("Slovenian", "sl slv"),
    ("Macedonian", "mk mac mkd"),
    ("Belarusian", "be bel"),
    ("Kazakh", "kk kaz"),
    ("Uzbek", "uz uzb"),
    ("Azerbaijani", "az aze"),
    ("Georgian", "ka geo kat"),
    ("Armenian", "hy arm hye"),
    ("Tatar", "tt tat"),
    ("Indonesian", "id ind"),
    ("Malay", "ms may msa"),
    ("Tamil", "ta tam"),
    ("Telugu", "te tel"),
    ("Malayalam", "ml mal"),
    ("Catalan", "ca cat"),
];

static TABLE: LazyLock<HashMap<String, &'static str>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for &(name, codes) in NAMES {
        map.insert(name.to_ascii_lowercase(), name);
        for code in codes.split(' ') {
            map.insert(code.to_string(), name);
        }
    }
    map
});

/// Трекеры, у которых кириллица в названии — украинская, а не русская.
const UKRAINIAN_TRACKERS: [&str; 2] = ["toloka", "mazepa"];

/// `IsUkrainianTracker`: раздача только с украинских трекеров. В сводной
/// раздаче (`trackerName` через запятую) украинским должен быть каждый трекер:
/// «toloka, mazepa» — да, «rutor, toloka» — нет. Регистр — как у
/// `OrdinalIgnoreCase` (у этих имён он совпадает с ASCII).
pub fn is_ukrainian_tracker(tracker: &str) -> bool {
    !tracker.trim().is_empty()
        && tracker.split(',').all(|t| {
            let t = t.trim();
            UKRAINIAN_TRACKERS.iter().any(|u| t.eq_ignore_ascii_case(u))
        })
}

/// `Name`: английское название для кода языка. Код — до первого `-` или `_`
/// (`ru-RU`, `pt_BR`) без учёта регистра. `und`, `mul`, `zxx`, `mis` и
/// частные коды `qaa`–`qtz` языка не несут — `None`; неизвестный, но годный код
/// (две-три латинские буквы) — как есть; прочее — `None`.
pub fn name(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let lower = to_lower(value);
    let code = lower.split(['-', '_']).next().unwrap_or_default();
    if is_junk(code) {
        return None;
    }
    if let Some(name) = TABLE.get(code) {
        return Some((*name).to_string());
    }
    is_code(code).then(|| code.to_string())
}

/// `^(und|mul|zxx|mis|q[a-t][a-z])$`.
fn is_junk(code: &str) -> bool {
    matches!(
        code.as_bytes(),
        b"und" | b"mul" | b"zxx" | b"mis" | [b'q', b'a'..=b't', b'a'..=b'z']
    )
}

/// `^[a-z]{2,3}$`. У .NET `$` допускает ещё и `\n` в конце («ru\n-x» там —
/// код «ru\n»); здесь это не код.
fn is_code(code: &str) -> bool {
    (2..=3).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase())
}

/// `Resolve`: основной язык (догадка по алфавиту названия) первым, затем
/// известные языки раздачи — без него, без повторов и мусора, по порядку
/// байтов (у `StringComparer.Ordinal` он тот же: названия и коды — ASCII).
pub fn resolve<S: AsRef<str>>(primary_code: &str, known: &[S]) -> Vec<String> {
    let primary = name(primary_code);
    let mut rest: Vec<String> = known
        .iter()
        .filter_map(|k| name(k.as_ref()))
        .filter(|n| Some(n) != primary.as_ref())
        .collect();
    rest.sort_unstable();
    rest.dedup();
    primary.into_iter().chain(rest).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_in_all_three_forms_and_the_name_itself() {
        for v in ["fr", "fre", "fra", "french", "French", "FRENCH"] {
            assert_eq!(name(v).as_deref(), Some("French"), "{v}");
        }
        for v in ["de", "ger", "deu"] {
            assert_eq!(name(v).as_deref(), Some("German"), "{v}");
        }
        for v in ["no", "nor", "nb", "nob", "nn", "nno"] {
            assert_eq!(name(v).as_deref(), Some("Norwegian"), "{v}");
        }
        assert_eq!(name("iw").as_deref(), Some("Hebrew"));
        assert_eq!(name("rus").as_deref(), Some("Russian"));
        assert_eq!(name("ukr").as_deref(), Some("Ukrainian"));
        assert_eq!(name("eng").as_deref(), Some("English"));
    }

    #[test]
    fn region_and_spaces_are_cut() {
        assert_eq!(name("ru-RU").as_deref(), Some("Russian"));
        assert_eq!(name("pt_BR").as_deref(), Some("Portuguese"));
        assert_eq!(name("en-US").as_deref(), Some("English"));
        assert_eq!(name(" RUS ").as_deref(), Some("Russian"));
        assert_eq!(name("\tUkr\u{a0}").as_deref(), Some("Ukrainian"));
        assert_eq!(name("zh-Hant-TW").as_deref(), Some("Chinese"));
        // Неизвестный регион годного кода — тоже как есть.
        assert_eq!(name("kur-IQ").as_deref(), Some("kur"));
    }

    #[test]
    fn junk_codes_are_dropped() {
        for v in [
            "und", "mul", "zxx", "mis", "qaa", "qtz", "QAA", "und-Latn", "mis_x",
        ] {
            assert_eq!(name(v), None, "{v}");
        }
        // За частным диапазоном qaa–qtz — обычные коды.
        assert_eq!(name("quz").as_deref(), Some("quz"));
        assert_eq!(name("qa").as_deref(), Some("qa"));
    }

    #[test]
    fn unknown_well_formed_code_stays_as_is() {
        assert_eq!(name("kur").as_deref(), Some("kur"));
        assert_eq!(name("XX").as_deref(), Some("xx"));
    }

    #[test]
    fn garbage_is_dropped() {
        for v in [
            "",
            "   ",
            "r",
            "russ",
            "ru1",
            "р",
            "ру",
            "-ru",
            "_",
            "ru s",
            "ru\nx",
            "&lt;",
            "日本",
            "esperanto",
        ] {
            assert_eq!(name(v), None, "{v:?}");
        }
    }

    #[test]
    fn primary_first_then_sorted_without_duplicates() {
        assert_eq!(resolve("rus", &[] as &[&str]), ["Russian"]);
        assert_eq!(
            resolve(
                "rus",
                &[
                    " RUS ", "fre", "fra", "en-US", "und", "mul", "zxx", "qaa", "kur"
                ]
            ),
            ["Russian", "English", "French", "kur"]
        );
        assert_eq!(
            resolve("eng", &["ukr", "rus", "eng", "english", "uk", "ru-RU"]),
            ["English", "Russian", "Ukrainian"]
        );
        // Порядок — байтовый: заглавные названия раньше строчных кодов.
        assert_eq!(
            resolve("ukr", &["zz", "Thai", "aa", "ara"]),
            ["Ukrainian", "Arabic", "Thai", "aa", "zz"]
        );
    }

    #[test]
    fn only_ukrainian_trackers() {
        for t in [
            "toloka",
            "mazepa",
            " Toloka ",
            "toloka, mazepa",
            "MAZEPA,toloka",
        ] {
            assert!(is_ukrainian_tracker(t), "{t}");
        }
        for t in [
            "",
            " ",
            "jacred",
            "rutor, toloka",
            "toloka, rutor",
            "toloka,",
            "toloka, ",
            "tolokamazepa",
            // Знак Кельвина: у `OrdinalIgnoreCase` он не `k`.
            "tolo\u{212a}a",
        ] {
            assert!(!is_ukrainian_tracker(t), "{t:?}");
        }
    }

    #[test]
    fn every_code_has_one_name() {
        let mut seen = HashMap::new();
        for &(name, codes) in NAMES {
            for code in codes.split(' ').chain([name.to_ascii_lowercase().as_str()]) {
                if let Some(prev) = seen.insert(code.to_string(), name) {
                    panic!("{code}: {prev} и {name}");
                }
            }
        }
    }
}
