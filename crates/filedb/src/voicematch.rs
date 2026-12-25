//! Озвучки в названии раздачи и в названии аудиодорожки — порт
//! `FileDB.Voices.cs` C#-оригинала (jacred-fdb/jacred#255); словарь —
//! `voices.rs`. Осознанное отличие от Go: тот ищет каждое имя `allVoices`
//! подстрокой и находит «Интер» в «Интерны», а фамилию режиссёра принимает за
//! переводчика.
//!
//! Название делится на слова, и слова сравниваются со словарём: самое длинное
//! имя первым и без перекрытий, так что «Selena International» не даёт ещё и
//! «Selena». Разные написания показываются под одним именем («FoxLife» и «Fox
//! Life», «Сербин» и «Ю. Сербин»).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::voices::{
    ALL_VOICES, RUS_VOICES, UKR_VOICES, VOICE_ALIASES, VOICE_DROPPED, VOICE_EXACT, VOICE_RUS,
    VOICE_STOP_WORDS, VOICE_TRACK_STUDIOS, VOICE_UKR,
};

/// Озвучка, найденная в тексте.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Voice {
    pub name: &'static str,
    /// `false` — общее слово словаря («Мосфильм»): не озвучка, но язык раздачи
    /// по нему виден.
    pub shown: bool,
}

/// `MatchVoices`: озвучки `text` в порядке появления, с повторами.
///
/// В названии раздачи (`is_title`) до первого года берутся только ведущие
/// скобки `[…]`: там трекеры пишут название и режиссёра («Белорусский вокзал
/// (Андрей Смирнов) [1971, …]»).
pub(crate) fn match_voices(text: &str, is_title: bool) -> Vec<Voice> {
    let text = &*compose(text);
    let (words, low) = split_words(text);
    let word = |i: usize| &text[words[i].at.clone()];
    let low = |i: usize| &low[words[i].low.clone()];
    // Что стоит между словом и следующим (после последнего — до конца строки).
    let after = |i: usize| {
        let end = words.get(i + 1).map_or(text.len(), |w| w.at.start);
        &text[words[i].at.end..end]
    };
    let n = words.len();
    let year = if is_title {
        (0..n).position(|i| is_year(word(i))).unwrap_or(0)
    } else {
        0
    };
    // Байт, на котором кончаются ведущие скобки; их нет — 0. В названии дорожки
    // ничего не решает: там годятся все слова.
    let lead = text.len() - text.trim_start().len();
    let lead_end = match text[lead..].find(']') {
        Some(end) if text[lead..].starts_with('[') => lead + end,
        _ => 0,
    };
    // «Original AC3 (IVI)»: онлайн-кинотеатр — источник оригинальной дорожки,
    // а не её студия.
    let original = n > 0 && matches!(low(0), "original" | "оригинал" | "оригінал");

    let dict = &*DICTIONARY;
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let mut hit = dict
            .names
            .get(low(i))
            .filter(|e| e.exact.is_empty() || e.exact.contains(&word(i)));
        // «НТВ+»: плюс сразу за словом — часть имени.
        if after(i).starts_with('+')
            && let Some(plus) = dict.names.get(&format!("{} плюс", low(i)))
        {
            hit = Some(plus);
        }
        let mut len = 1;
        if dict.first_words.contains(low(i)) {
            let mut key = low(i).to_string();
            for j in i + 1..n.min(i + dict.max_words) {
                let Some(join) = join(after(j - 1)) else {
                    break;
                };
                key.push(join);
                key.push_str(low(j));
                if let Some(longer) = dict.names.get(&key) {
                    hit = Some(longer);
                    len = j - i + 1;
                }
            }
        }
        let Some(e) = hit else {
            i += 1;
            continue;
        };
        if i >= year || words[i].at.start < lead_end {
            out.push(Voice {
                name: e.name,
                // В названии дорожки часть общих слов — студия: «MVO (Карусель)».
                shown: !e.hidden || !is_title && !original && VOICE_TRACK_STUDIOS.contains(&e.name),
            });
        }
        i += len;
    }
    out
}

/// `CanonicalVoice`: имя, под которым озвучка показывается («FoxLife» → «Fox
/// Life», «Сербин» → «Ю. Сербин»). Неизвестное имя — как есть.
pub(crate) fn canonical_voice(name: &str) -> &str {
    voice_key(name)
        .and_then(|key| DICTIONARY.names.get(&key))
        .map_or(name, |e| e.name)
}

/// Виден ли по озвучке русский язык.
pub(crate) fn is_russian(name: &str) -> bool {
    DICTIONARY.rus.contains(name)
}

/// Виден ли по озвучке украинский язык.
pub(crate) fn is_ukrainian(name: &str) -> bool {
    DICTIONARY.ukr.contains(name)
}

/// Слово текста: байты в нём и байты строчной формы в общем буфере.
struct Word {
    at: Range<usize>,
    low: Range<usize>,
}

/// Слова `[\p{L}\p{N}]+` и буфер их строчных форм.
fn split_words(text: &str) -> (Vec<Word>, String) {
    let mut words: Vec<Word> = Vec::new();
    let mut low = String::with_capacity(text.len());
    let mut inside = false;
    for (at, c) in text.char_indices() {
        if !is_word_char(c) {
            inside = false;
            continue;
        }
        if !inside {
            words.push(Word {
                at: at..at,
                low: low.len()..low.len(),
            });
            inside = true;
        }
        push_lower(c, &mut low);
        let w = words.last_mut().expect("слово начато");
        w.at.end = at + c.len_utf8();
        w.low.end = low.len();
    }
    (words, low)
}

/// Буква или цифра .NET: `\p{L}` и `\p{N}`. Руна вне BMP — в C# пара
/// суррогатов, а они не буквы.
fn is_word_char(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric();
    }
    if matches!(c, 'Ѐ'..='ҁ') {
        return true;
    }
    let mut buf = [0u8; 4];
    u32::from(c) <= 0xFFFF && RE_WORD_CHAR.is_match(c.encode_utf8(&mut buf))
}

/// Нижний регистр ключа словаря: ё и е — одна буква.
fn push_lower(c: char, out: &mut String) {
    match c {
        'ё' | 'Ё' => out.push('е'),
        _ => out.extend(c.to_lowercase()),
    }
}

/// Год: четыре цифры, 19xx или 20xx.
fn is_year(word: &str) -> bool {
    word.len() == 4
        && (word.starts_with("19") || word.starts_with("20"))
        && word.bytes().all(|b| b.is_ascii_digit())
}

/// `VoiceJoin`: чем в ключе словаря соединяются два слова, между которыми
/// стоит `sep`. `None` — на этом месте кончается группа названия, и одно имя
/// через него не продолжается.
fn join(sep: &str) -> Option<char> {
    if sep == "+" {
        return Some('+');
    }
    (!sep.contains(GROUP_END)).then_some(' ')
}

const GROUP_END: [char; 13] = [
    '|', '/', '\\', ',', ';', '(', ')', '[', ']', '{', '}', '@', '+',
];

/// `VoiceKey`: ключ словаря — строчные слова через пробел («1+1» — через
/// плюс), плюс в конце имени — « плюс» («НТВ+»). `None` — внутри имени
/// кончается группа, и в названии его не найти.
fn voice_key(name: &str) -> Option<String> {
    let name = &*compose(name);
    let (words, low) = split_words(name);
    let mut key = String::with_capacity(low.len() + words.len());
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            key.push(join(&name[words[i - 1].at.end..w.at.start])?);
        }
        key.push_str(&low[w.low.clone()]);
    }
    if name.trim_end().ends_with('+') {
        key.push_str(" плюс");
    }
    Some(key)
}

/// Собирает «й», «ё» и «ї», которые часть названий пишет двумя рунами («и» и
/// U+0306), — вместо `Normalize(FormC)` C#, для которого понадобились бы таблицы
/// Unicode. Других составных букв в словаре нет, в том числе латинских с
/// диакритикой (`the_dictionary_has_no_other_composed_letters`), так что
/// потерять имя из-за этого нельзя. Разница с C# одна: разложенная буква не из
/// этих трёх кончает слово, и «Нотӓ» здесь — «Нота», а в C# — другое слово.
fn compose(text: &str) -> Cow<'_, str> {
    if !text.contains(['\u{306}', '\u{308}']) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let whole = match (out.chars().next_back(), c) {
            (Some('и'), '\u{306}') => 'й',
            (Some('И'), '\u{306}') => 'Й',
            (Some('е'), '\u{308}') => 'ё',
            (Some('Е'), '\u{308}') => 'Ё',
            (Some('і'), '\u{308}') => 'ї',
            (Some('І'), '\u{308}') => 'Ї',
            _ => {
                out.push(c);
                continue;
            }
        };
        out.pop();
        out.push(whole);
    }
    Cow::Owned(out)
}

/// Имя словаря.
#[derive(Debug)]
struct Entry {
    /// Под каким именем показывается.
    name: &'static str,
    /// Общее слово: само по себе не показывается.
    hidden: bool,
    /// Если не пусто, годятся только эти написания слова: «DEEP», но не «Deep».
    exact: Vec<&'static str>,
}

/// `VoiceDictionary`.
struct Dictionary {
    /// Ключ ([`voice_key`]) → имя.
    names: HashMap<String, Entry>,
    /// Первые слова ключей из нескольких слов.
    first_words: HashSet<String>,
    /// Сколько слов в самом длинном ключе.
    max_words: usize,
    rus: HashSet<&'static str>,
    ukr: HashSet<&'static str>,
}

static DICTIONARY: LazyLock<Dictionary> = LazyLock::new(|| {
    // Написание → имя, под которым показывается.
    let shown: HashMap<&str, &str> = VOICE_ALIASES
        .iter()
        .flat_map(|(name, spellings)| spellings.iter().map(move |s| (*s, *name)))
        .collect();
    let mut names: HashMap<String, Entry> = HashMap::new();
    // Общие слова — последними: фраз вроде «Александр Котов» в других списках нет.
    let spellings = VOICE_ALIASES
        .iter()
        .map(|(name, _)| name)
        .chain(ALL_VOICES)
        .chain(VOICE_ALIASES.iter().flat_map(|(_, spellings)| *spellings))
        .chain(VOICE_STOP_WORDS);
    for &x in spellings {
        if VOICE_DROPPED.contains(&x) {
            continue;
        }
        let Some(key) = voice_key(x) else { continue };
        // Имя ключу даёт первое написание, следующие добавляют только точные
        // формы: у «ТеТ» и «ТЕТ» один ключ, и годятся обе.
        let e = names.entry(key).or_insert_with(|| Entry {
            name: shown.get(x).unwrap_or(&x),
            hidden: false,
            exact: Vec::new(),
        });
        // Ключ скрыт, если общее слово — любое из его написаний («ДІМ» как «Дім»).
        e.hidden |= VOICE_STOP_WORDS.contains(&x);
        if VOICE_EXACT.contains(&x) && !e.exact.contains(&x) {
            e.exact.push(x);
        }
    }
    let mut first_words = HashSet::new();
    let mut max_words = 0;
    for key in names.keys() {
        let words: Vec<&str> = key.split([' ', '+']).collect();
        if words.len() > 1 {
            first_words.insert(words[0].to_string());
        }
        max_words = max_words.max(words.len());
    }
    // Имена списков языков — тоже в показываемом виде.
    let canonical = |lists: [&[&'static str]; 2]| {
        lists
            .concat()
            .into_iter()
            .map(|x| {
                voice_key(x)
                    .and_then(|key| names.get(&key))
                    .map_or(x, |e| e.name)
            })
            .collect()
    };
    let (rus, ukr) = (
        canonical([RUS_VOICES, VOICE_RUS]),
        canonical([UKR_VOICES, VOICE_UKR]),
    );
    Dictionary {
        names,
        first_words,
        max_words,
        rus,
        ukr,
    }
});

static RE_WORD_CHAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}]$").expect("regex"));

#[cfg(test)]
mod tests {
    use super::*;

    /// Озвучки текста; скрытые — с `-` впереди.
    fn found(text: &str, is_title: bool) -> Vec<String> {
        match_voices(text, is_title)
            .iter()
            .map(|v| format!("{}{}", if v.shown { "" } else { "-" }, v.name))
            .collect()
    }

    #[test]
    fn names_are_matched_like_csharp() {
        for (text, want) in [
            // Повторы остаются: их убирает запись. После найденного имени
            // разбор идёт со следующего слова, а не с его второго.
            ("LostFilm LostFilm", &["LostFilm", "LostFilm"][..]),
            (
                "Selena International Selena",
                &["Selena International", "Selena International"],
            ),
            ("Fox Life Сербин", &["Fox Life", "Ю. Сербин"]),
            // Студия, которую C# считает релиз-группой.
            (
                "Ultradox, Ultradox Studio | UltradoxStudio",
                &["Ultradox", "Ultradox", "Ultradox"],
            ),
            // Начало длинного имени без конца — короткое имя или ничего.
            ("Parovoz", &[]),
            ("Интер Фильм", &["Интер Фильм"]),
            ("Интер LostFilm", &["Інтер", "LostFilm"]),
            // Группа названия кончается: имя через неё не продолжается.
            ("Fox-Life", &["Fox Life"]),
            ("Fox. & Life", &["Fox Life"]),
            ("Fox | Life", &[]),
            ("Fox / Life", &[]),
            ("Fox \\ Life", &[]),
            ("Fox, Life", &[]),
            ("Fox; Life", &[]),
            ("Fox (Life", &[]),
            ("Fox) Life", &[]),
            ("Fox [Life", &[]),
            ("Fox] Life", &[]),
            ("Fox {Life", &[]),
            ("Fox} Life", &[]),
            ("Fox @ Life", &[]),
            ("Fox + Life", &[]),
            ("Fox+Life", &[]),
            // «+» вплотную — между словами имени или в его конце.
            ("1+1", &["1+1"]),
            ("1 + 1", &[]),
            ("1 1", &[]),
            ("НТВ+", &["НТВ+"]),
            ("НТВ +", &["НТВ"]),
            ("НТВ+ LostFilm", &["НТВ+", "LostFilm"]),
            ("НТВ", &["НТВ"]),
            // Ключ: регистр, ё и разложенные буквы не важны.
            ("хрусталёв", &["М. Латышев"]),
            ("ХРУСТАЛЁВ", &["М. Латышев"]),
            ("А. Карповскии\u{306}", &["А. Карповский"]),
            // Точное написание — только у имени из одного слова.
            ("DEEP", &["DEEP"]),
            ("deep", &[]),
            // Руна вне BMP и римская цифра (Nl) — как в .NET: первая не
            // часть слова, вторая — часть.
            ("\u{1D400}LostFilm\u{1D400}", &["LostFilm"]),
            ("LostFilmⅡ", &[]),
            ("LostFilm²", &[]),
            // Знак тысяч U+0482 стоит среди букв кириллицы, но сам не буква.
            ("LostFilm\u{482}", &["LostFilm"]),
            // Самое длинное имя словаря — пять слов.
            ("Диктор компании C.D.V.", &["диктор CDV"]),
            ("", &[]),
            ("| ()", &[]),
        ] {
            assert_eq!(found(text, false), want, "{text}");
        }
    }

    /// Общие слова в названии дорожки — студии, но не у оригинальной.
    #[test]
    fn channels_are_studios_in_track_titles() {
        for (text, title, track) in [
            ("MVO (Карусель)", "-Карусель", "Карусель"),
            ("Original (Карусель)", "-Карусель", "-Карусель"),
            ("Оригинал (Карусель)", "-Карусель", "-Карусель"),
            ("Оригінал (Карусель)", "-Карусель", "-Карусель"),
            ("MVO Original (Карусель)", "-Карусель", "Карусель"),
            // Общее слово, но не студия.
            ("Мосфильм", "-Мосфильм", "-Мосфильм"),
        ] {
            assert_eq!(found(text, true), [title], "{text}");
            assert_eq!(found(text, false), [track], "{text}");
        }
    }

    #[test]
    fn a_title_starts_with_its_year() {
        for (text, want) in [
            ("LostFilm 1999 AlexFilm", &["AlexFilm"][..]),
            ("LostFilm 2099 AlexFilm", &["AlexFilm"]),
            // Первый год; года нет — всё название.
            (
                "Kerob 1999 AlexFilm 2001 LostFilm",
                &["AlexFilm", "LostFilm"],
            ),
            ("LostFilm 1899 AlexFilm", &["LostFilm", "AlexFilm"]),
            ("LostFilm 2100 AlexFilm", &["LostFilm", "AlexFilm"]),
            ("LostFilm 199 AlexFilm", &["LostFilm", "AlexFilm"]),
            ("LostFilm 19999 AlexFilm", &["LostFilm", "AlexFilm"]),
            ("LostFilm 199x AlexFilm", &["LostFilm", "AlexFilm"]),
            ("LostFilm 1999г AlexFilm", &["LostFilm", "AlexFilm"]),
            ("LostFilm 19９9 AlexFilm", &["LostFilm", "AlexFilm"]),
            // Ведущие скобки — до первой «]», и только если с них начинается.
            ("[LostFilm, AlexFilm] Kerob 1999", &["LostFilm", "AlexFilm"]),
            ("          [LostFilm] Kerob 1999", &["LostFilm"]),
            (" \t[LostFilm] Kerob 1999", &["LostFilm"]),
            ("[LostFilm] [Kerob] 1999", &["LostFilm"]),
            ("x [LostFilm] 1999", &[]),
            ("(LostFilm] 1999", &[]),
            ("[LostFilm 1999", &[]),
        ] {
            assert_eq!(found(text, true), want, "{text}");
        }
        // В дорожке год ничего не значит.
        assert_eq!(found("LostFilm 1999", false), ["LostFilm"]);
    }

    #[test]
    fn canonical_names() {
        for (name, want) in [
            ("FoxLife", "Fox Life"),
            ("Сербин", "Ю. Сербин"),
            ("LostFilm", "LostFilm"),
            ("lostfilm", "LostFilm"),
            ("Inter", "Інтер"),
            ("НТВ+ ", "НТВ+"),
            ("1+1", "1+1"),
            ("А. Карповскии\u{306}", "А. Карповский"),
            // Точное написание и скрытые слова здесь не важны.
            ("deep", "DEEP"),
            ("ivi", "IVI"),
            ("Unknown Studio", "Unknown Studio"),
            // Группа внутри имени: такого ключа не бывает.
            ("Fox | Life", "Fox | Life"),
            ("", ""),
            ("+", "+"),
        ] {
            assert_eq!(canonical_voice(name), want, "{name}");
        }
    }

    #[test]
    fn languages_of_voices() {
        for (name, rus, ukr) in [
            ("LostFilm", true, false),
            ("Інтер", false, true),
            // Списки языков знают и другие написания показываемого имени.
            ("Ю. Сербин", true, false),
            ("Д. Пучков", true, false),
            // Из `VOICE_RUS` и `VOICE_UKR`.
            ("Мосфильм-Мастер", true, false),
            ("Робота Голосом", false, true),
            ("Syncmer", false, false),
            ("Unknown Studio", false, false),
        ] {
            assert_eq!((is_russian(name), is_ukrainian(name)), (rus, ukr), "{name}");
        }
    }

    /// Размеры таблиц и словаря — как у C#-исходника, из которого они взяты, и
    /// Ultradox: он не в общих словах, а в `VOICE_ALIASES`.
    #[test]
    fn the_dictionary_is_complete() {
        let sizes = [
            ALL_VOICES.len(),
            RUS_VOICES.len(),
            UKR_VOICES.len(),
            VOICE_TRACK_STUDIOS.len(),
            VOICE_DROPPED.len(),
            VOICE_STOP_WORDS.len(),
            VOICE_EXACT.len(),
            VOICE_RUS.len(),
            VOICE_UKR.len(),
            VOICE_ALIASES.len(),
            VOICE_ALIASES.iter().map(|(_, s)| s.len()).sum(),
        ];
        assert_eq!(sizes, [932, 580, 56, 24, 33, 95, 39, 44, 21, 268, 766]);
        let d = &*DICTIONARY;
        assert_eq!(d.names.len(), 1382);
        assert_eq!(d.names.values().filter(|e| e.hidden).count(), 95);
        assert_eq!(d.names.values().filter(|e| !e.exact.is_empty()).count(), 34);
        assert_eq!((d.first_words.len(), d.max_words), (426, 5));
        assert_eq!((d.rus.len(), d.ukr.len()), (570, 65));
    }

    /// [`compose`] собирает только «й», «ё» и «ї». Этого хватает, пока других
    /// букв, у которых есть разложенная форма, в словаре нет: новая буква из
    /// этих диапазонов («é», «ў», «ґ» — без разложения) уронит тест.
    #[test]
    fn the_dictionary_has_no_other_composed_letters() {
        let lists = [ALL_VOICES, RUS_VOICES, UKR_VOICES, VOICE_STOP_WORDS];
        let texts = VOICE_ALIASES
            .iter()
            .flat_map(|(name, spellings)| [name].into_iter().chain(*spellings))
            .chain(lists.into_iter().flatten());
        for c in texts.flat_map(|t| t.chars()) {
            let known = c.is_ascii()
                || matches!(
                    c,
                    'А'..='я' | 'ё' | 'Ё' | 'ї' | 'Ї' | 'і' | 'І' | 'є' | 'Є' | 'ґ' | 'Ґ'
                )
                || !c.is_alphanumeric() && !matches!(c, '\u{300}'..='\u{36F}');
            assert!(known, "{c:?}");
        }
    }

    #[test]
    fn compose_joins_three_letters() {
        assert_eq!(
            compose("и\u{306}И\u{306}е\u{308}Е\u{308}і\u{308}І\u{308}"),
            "йЙёЁїЇ"
        );
        // Знак не к своей букве, без буквы и повторный — как был.
        let other = "\u{306}е\u{306}и\u{308}йu\u{306}о\u{308}";
        assert_eq!(compose(other), other);
        assert_eq!(compose("и\u{306}\u{306}"), "й\u{306}");
    }
}
