//! Запасные запросы для поиска — порт `core/searchquery.go` и
//! `server/searchfallback.go` из jacred-go.
//!
//! Клиенты дописывают к названию сезон, серию и год (`The Boys S02E03`,
//! `The Matrix 1999`), а в базе лежит голое название, и `searchName` такого
//! запроса ничего не находит. Каждый запасной запрос пробуется **только если
//! исходный ничего не нашёл**: так название, которое само кончается годом
//! (`Blade Runner 2049`), продолжает искаться как есть.
//!
//! Регулярные выражения переписаны с классами ASCII: в Go `\b`, `\d`, `\s` и
//! `\D` — только ASCII, а в `regex` для Rust — Unicode.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use ulov_filedb::gostr::{equal_fold, to_lower};

/// `S01E05`, `s1e1`, `S01`, `E05`, `1x05`. Серия — до четырёх цифр, как в
/// C#-оригинале (jacred-fdb, #277): у долгих аниме номер серии сквозной
/// (`One Piece S01E1170` от AIOStreams). У Go — до трёх, и такой запрос
/// ничего не находит.
static SEASON_EPISODE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?-u:\b)(s([0-9]{1,2})e([0-9]{1,4})|s([0-9]{1,2})|e([0-9]{1,4})|([0-9]{1,2})x([0-9]{1,4}))(?-u:\b)",
    )
    .unwrap()
});

/// `2 сезон`, `1-2 сезон` и всё после.
static RUSSIAN_SEASON_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\t\n\f\r ]*([0-9]{1,2})(?:[\t\n\f\r ]*-[\t\n\f\r ]*[0-9]{1,2})?[\t\n\f\r ]*сезон.*$",
    )
    .unwrap()
});

/// `Season 2`, `Сезон 2`.
static SEASON_WORD_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\t\n\f\r ])(?:season|сезон)[\t\n\f\r ]*([0-9]{1,2})(?:[^0-9].*)?$")
        .unwrap()
});

/// Поиск по идентификатору — не название, его не трогаем.
static ID_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[\t\n\f\r ]*(tt[0-9]{5,}|kp[0-9]+|[0-9]{5,})[\t\n\f\r ]*$").unwrap()
});

static MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\t\n\f\r ]{2,}").unwrap());

/// Год выпуска в конце: `The Matrix 1999`, `Матрица (1999)`.
static TRAILING_YEAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\t\n\f\r ])[(\[]?((?:19|20)[0-9]{2})[)\]]?[\t\n\f\r ]*$").unwrap()
});

fn atoi_safe(s: &str) -> i64 {
    s.trim()
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .unwrap_or(0)
}

/// `StripSeasonEpisode`: запрос без сезона и серии, сезон и серия (0 — не было).
/// Пустая строка — убирать нечего.
pub fn strip_season_episode(query: &str) -> (String, i64, i64) {
    let original = query.trim();
    if original.is_empty() || ID_QUERY.is_match(original) {
        return (String::new(), 0, 0);
    }
    let mut out = original.to_string();
    let (mut season, mut episode) = (0, 0);
    let mut matched = false;

    if let Some(m) = RUSSIAN_SEASON_SUFFIX.captures(&out) {
        season = atoi_safe(&m[1]);
        out = RUSSIAN_SEASON_SUFFIX.replace_all(&out, "").into_owned();
        matched = true;
    }
    if let Some(m) = SEASON_WORD_SUFFIX.captures(&out) {
        if season == 0 {
            season = atoi_safe(&m[1]);
        }
        out = SEASON_WORD_SUFFIX.replace_all(&out, "").into_owned();
        matched = true;
    }
    for m in SEASON_EPISODE_TOKEN.captures_iter(&out) {
        matched = true;
        let g = |i: usize| m.get(i).map_or("", |x| x.as_str());
        let set = |slot: &mut i64, v: &str| {
            if *slot == 0 {
                *slot = atoi_safe(v);
            }
        };
        if !g(2).is_empty() {
            set(&mut season, g(2));
            set(&mut episode, g(3));
        } else if !g(4).is_empty() {
            set(&mut season, g(4));
        } else if !g(5).is_empty() {
            set(&mut episode, g(5));
        } else if !g(6).is_empty() {
            set(&mut season, g(6));
            set(&mut episode, g(7));
        }
    }
    if !matched {
        // Чистка ниже — только для того, что оставило удаление: без совпадения
        // она переписала бы обычные названия («48 Hrs.» → «48 Hrs»).
        return (String::new(), 0, 0);
    }
    let out = SEASON_EPISODE_TOKEN.replace_all(&out, "");
    let out = MULTI_SPACE.replace_all(&out, " ");
    let out = out.trim_matches(|c| " -–—,.".contains(c));
    if out.is_empty() || equal_fold(out, original) {
        return (String::new(), 0, 0);
    }
    (out.to_string(), season, episode)
}

/// `StripTrailingYear`: запрос без года в конце и сам год.
pub fn strip_trailing_year(query: &str) -> (String, i64) {
    let original = query.trim();
    if original.is_empty() || ID_QUERY.is_match(original) {
        return (String::new(), 0);
    }
    let Some(m) = TRAILING_YEAR.captures(original) else {
        return (String::new(), 0);
    };
    let year = atoi_safe(&m[1]);
    let out = TRAILING_YEAR.replace_all(original, "");
    let out = MULTI_SPACE.replace_all(out.trim(), " ");
    let out = out.trim_matches(|c| " -–—,".contains(c));
    if out.is_empty() || equal_fold(out, original) {
        return (String::new(), 0);
    }
    (out.to_string(), year)
}

/// Ещё один запрос, который стоит попробовать, и что из него вырезано.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fallback {
    pub query: String,
    pub season: i64,
    pub episode: i64,
    pub year: i64,
}

const MAX_FALLBACKS: usize = 3;

/// `searchFallbacks`: запросы на случай, если `query` ничего не нашёл, лучший
/// первым; не больше трёх, без повторов.
pub fn search_fallbacks(query: &str) -> Vec<Fallback> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::from([to_lower(query.trim())]);
    let mut add = |q: &str, season, episode, year| {
        let q = q.trim();
        let key = to_lower(q);
        if q.is_empty() || seen.contains(&key) || out.len() >= MAX_FALLBACKS {
            return;
        }
        seen.insert(key);
        out.push(Fallback {
            query: q.to_string(),
            season,
            episode,
            year,
        });
    };
    let (no_se, season, episode) = strip_season_episode(query);
    if !no_se.is_empty() {
        add(&no_se, season, episode, 0);
    }
    let (no_year, year) = strip_trailing_year(query);
    if !no_year.is_empty() {
        add(&no_year, 0, 0, year);
    }
    if !no_se.is_empty() {
        let (both, y) = strip_trailing_year(&no_se);
        if !both.is_empty() {
            add(&both, season, episode, y);
        }
    }
    if !no_year.is_empty() {
        let (both, s, e) = strip_season_episode(&no_year);
        if !both.is_empty() {
            add(&both, s, e, year);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_like_go() {
        assert_eq!(
            strip_season_episode("The Boys S02E03"),
            ("The Boys".into(), 2, 3)
        );
        assert_eq!(
            strip_season_episode("Пацаны 2 сезон 1080p"),
            ("Пацаны".into(), 2, 0)
        );
        assert_eq!(
            strip_season_episode("Пацаны Season 2"),
            ("Пацаны".into(), 2, 0)
        );
        assert_eq!(
            strip_season_episode("The Boys 1x05"),
            ("The Boys".into(), 1, 5)
        );
        assert_eq!(strip_season_episode("ПацаныS01"), ("Пацаны".into(), 1, 0));
        assert_eq!(strip_season_episode("48 Hrs."), (String::new(), 0, 0));
        assert_eq!(strip_season_episode("tt0111161"), (String::new(), 0, 0));
        assert_eq!(
            strip_trailing_year("The Matrix 1999"),
            ("The Matrix".into(), 1999)
        );
        assert_eq!(
            strip_trailing_year("Матрица (1999)"),
            ("Матрица".into(), 1999)
        );
        assert_eq!(strip_trailing_year("Я, робот,"), (String::new(), 0));
        assert_eq!(strip_trailing_year("1917"), (String::new(), 0));
        let f = search_fallbacks("The Boys S02E03 2020");
        assert_eq!(
            f.iter().map(|f| f.query.as_str()).collect::<Vec<_>>(),
            ["The Boys 2020", "The Boys S02E03", "The Boys"]
        );
    }

    #[test]
    fn long_episode_numbers() {
        for (raw, want, season, episode) in [
            ("One Piece S01E05", "One Piece", 1, 5),
            ("One Piece S01E923", "One Piece", 1, 923),
            ("One Piece S01E1170", "One Piece", 1, 1170),
            ("One Piece s1e1170", "One Piece", 1, 1170),
            ("One Piece 1x923", "One Piece", 1, 923),
            ("One Piece 1x1170", "One Piece", 1, 1170),
            ("One Piece E923", "One Piece", 0, 923),
            ("One Piece E1170", "One Piece", 0, 1170),
            ("1923 S01E05", "1923", 1, 5),
            (
                "2001: A Space Odyssey S01E923",
                "2001: A Space Odyssey",
                1,
                923,
            ),
            (
                "Блич 1000-летняя война S01E1170",
                "Блич 1000-летняя война",
                1,
                1170,
            ),
        ] {
            assert_eq!(
                strip_season_episode(raw),
                (want.to_string(), season, episode),
                "{raw}"
            );
        }
        // Пять цифр — уже не серия.
        for raw in [
            "One Piece S01E11700",
            "One Piece E11700",
            "One Piece 1x11700",
        ] {
            assert_eq!(strip_season_episode(raw), (String::new(), 0, 0), "{raw}");
        }
        let f = search_fallbacks("One Piece S01E1170");
        assert_eq!(f[0].query, "One Piece");
        assert_eq!((f[0].season, f[0].episode), (1, 1170));
    }

    /// C# после «Имя 2019 S01» искал и голый «S01» (`a6e1850`) — первые сезоны
    /// чужих сериалов. Здесь метка только вырезается.
    #[test]
    fn a_season_token_never_becomes_a_query() {
        for (raw, want) in [
            ("Имя 2019 S01", &["Имя 2019", "Имя"][..]),
            ("Имя 2019 S01.", &["Имя 2019", "Имя"]),
            ("Имя S01", &["Имя"]),
            ("Имя S01 2019", &["Имя 2019", "Имя S01", "Имя"]),
            ("Имя Name S01E02", &["Имя Name"]),
            ("S01", &[]),
        ] {
            let got: Vec<String> = search_fallbacks(raw).into_iter().map(|f| f.query).collect();
            assert_eq!(got, want, "{raw}");
        }
    }

    #[test]
    fn titles_with_numbers_stay() {
        for raw in [
            "1923",
            "2001: Космическая одиссея",
            "Блич 1000-летняя война",
            "One Piece 923",
            "One Piece 1170",
            "Fight Club 1999",
            "Breaking Bad",
        ] {
            assert_eq!(strip_season_episode(raw), (String::new(), 0, 0), "{raw}");
        }
    }
}
