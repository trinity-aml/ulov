//! Тесты `seasonfilter.rs`. Таблицы `C#` — случаи из `SeasonEpisodeFilterTests.cs`
//! (настоящие названия раздач), остальные — по одному на каждую ветку шаблонов.
//! Все строки `reads_every_form` сверены с построчным переводом `ParseTitle` на
//! JavaScript, где шаблоны выполняет движок с возвратами, а строки
//! `reads_tracker_forms` — с тем же переводом, дополненным шаблонами из
//! комментариев к формам. Два случая C# здесь решены иначе, у них это сказано.

use std::time::{Duration, Instant};

use serde_json::json;

use super::*;

fn release(title: &str, seasons: Value) -> Torrent {
    let Value::Object(t) = json!({"title": title, "seasons": seasons}) else {
        unreachable!()
    };
    t
}

fn passes(title: &str, seasons: Value, season: i64, episode: Option<i64>) -> bool {
    let mut items = vec![release(title, seasons)];
    filter(&mut items, season, episode);
    items.len() == 1
}

/// Разбор одной строкой: `S1-3 E1-24`; `=` — сезон из `S01E05` или `01x05`,
/// `S1?` — первый сезон по догадке, `~E5` — серии из формы без «из», `-` — ничего.
fn read(title: &str) -> String {
    let Some(info) = parse_title(title) else {
        return "-".into();
    };
    let range = |first: i64, last: i64| {
        if first == last {
            first.to_string()
        } else {
            format!("{first}-{last}")
        }
    };
    let mut out = Vec::new();
    if let (Some(&first), Some(&last)) = (info.seasons.first(), info.seasons.last()) {
        assert!(
            info.seasons.iter().copied().eq(first..=last),
            "{title}: {:?}",
            info.seasons
        );
        let mark = if info.by_episode_mark { "=" } else { "" };
        out.push(format!("{mark}S{}", range(first, last)));
    }
    if info.first_season_by_default {
        out.push("S1?".into());
    }
    if let Some((first, last)) = info.episodes {
        let mark = if info.by_tracker_form { "~" } else { "" };
        out.push(format!("{mark}E{}", range(first, last)));
    }
    out.join(" ")
}

#[test]
fn reads_every_form() {
    for (title, want) in [
        // S01E05.
        ("S01E05", "=S1 E5"),
        ("Title s1 - e5.mkv", "=S1 E5"),
        ("S01._E05", "=S1 E5"),
        ("S00E05", "=S0 E5"),
        ("AS01E05", "=S1 E5"),
        ("S01E123", "=S1 E123"),
        ("S01/E05", "S1"),
        ("1S01E05", "-"),
        ("S001E05", "-"),
        // Отличие от C#: до четырёх цифр, и конец диапазона тоже, но не год.
        ("S01E1170", "=S1 E1170"),
        ("S01E11700", "-"),
        ("S01E1001-1080", "=S1 E1001-1080"),
        ("S01E1001-S01E1080", "=S1 E1001-1080"),
        ("S01E01-10800", "=S1 E1"),
        ("S01E01-1080p", "=S1 E1"),
        ("S01E05-1899", "=S1 E5-1899"),
        ("S01E05-1900", "=S1 E5"),
        ("S01E05-2100", "=S1 E5"),
        ("S01E05-2101", "=S1 E5-2101"),
        ("01x05-1080", "=S1 E5"),
        ("S01E01-04", "=S1 E1-4"),
        ("S01E01-E04", "=S1 E1-4"),
        ("S01E01-S01E04", "=S1 E1-4"),
        ("S01E01-S0104", "=S1 E1-4"),
        ("S01E01-012", "=S1 E1-12"),
        // Возврат .NET: сезону достаётся «0», а серии — «2».
        ("S01E01-S02", "=S1 E1-2"),
        ("S01E01-S123", "=S1 E1-3"),
        ("S01E01-S5", "=S1 E1"),
        ("S01E05-03", "=S1 E5"),
        ("S01E01-720p", "=S1 E1"),
        ("S01E01-E20P", "=S1 E1"),
        ("S01E01-20i", "=S1 E1"),
        ("S01E01-extra", "=S1 E1"),
        ("S02E03 S05E06", "=S2 E3"),
        ("01x05 S02E03", "=S2 E3"),
        // 01x05.
        ("01x05", "=S1 E5"),
        ("1X05", "=S1 E5"),
        ("01х07", "=S1 E7"),
        ("01Х07", "=S1 E7"),
        ("2x2", "-"),
        ("4x100", "-"),
        ("04x100", "=S4 E100"),
        ("4x100 01x05", "=S1 E5"),
        // «4x100-01» — одно совпадение, следующее ищется за ним.
        ("4x100-01x05", "-"),
        ("1-04x100", "-"),
        ("01x1234", "-"),
        ("123x05", "-"),
        ("1920x1080", "-"),
        ("01x05-07", "=S1 E5-7"),
        ("01x05-107", "=S1 E5-107"),
        ("01x07-05", "=S1 E7"),
        ("01x05-720p", "=S1 E5"),
        ("01-04x01-75", "=S1-4 E1-75"),
        ("10-04x05", "=S10 E5"),
        ("12х24 мин", "-"),
        ("12х24мин.", "-"),
        ("12х24 минуты", "-"),
        ("12x24 min", "-"),
        ("12x24 minute", "-"),
        ("12x24 minutes", "-"),
        ("12x24 mini", "=S12 E24"),
        ("12x24 minutex", "=S12 E24"),
        ("12x24 minutesx", "=S12 E24"),
        ("12x24 Минск", "=S12 E24"),
        ("12x24, 5 мин", "=S12 E24"),
        ("01x05-07 мин", "=S1 E5"),
        // «2nd Season»; прочитанное затёрто, и «Season 5» не остаётся.
        ("1st Season", "S1"),
        ("2nd  season", "S2"),
        ("3rd Season", "S3"),
        ("14th Season", "S14"),
        ("2ndSeason", "-"),
        ("2th", "-"),
        ("102nd Season", "-"),
        ("2nd Season 5", "S2"),
        // «2 сезон».
        ("2 сезон", "S2"),
        ("2сезон", "S2"),
        ("2й сезон", "S2"),
        ("2-Й СЕЗОН", "S2"),
        ("2\u{a0}сезон", "S2"),
        ("2\u{feff}сезон", "-"),
        ("2- сезон", "-"),
        ("2 сезон 5", "S2"),
        ("1-3 сезоны", "S1-3"),
        ("1-3-й сезоны", "S1-3"),
        ("3-1 сезон", "S3"),
        ("100 сезон", "-"),
        ("1-100 сезон", "-"),
        ("2 сезон, 3 сезон", "S2-3"),
        // «Сезон 2».
        ("Сезон 4", "S4"),
        ("Сезоны: 4", "S4"),
        ("Сезон № 4", "S4"),
        ("Сезон:4", "S4"),
        ("Сезон :: 4", "-"),
        ("Season 2", "S2"),
        ("Seasons 2", "-"),
        ("Межсезон 2", "-"),
        ("éсезон 2", "-"),
        // Символ вне BMP для .NET — не буква.
        ("𝒮сезон 2", "S2"),
        ("Сезон 123", "-"),
        ("Сезон 2-й", "S2"),
        ("Сезон 2-", "-"),
        ("Сезон 1-3", "S1-3"),
        ("Сезон 1-3-й", "S1-3"),
        ("Сезон 1-3-я", "-"),
        ("Сезон 1-100", "-"),
        ("Сезон 1-3 изба", "-"),
        ("Третий сезон 1-10 из 10", "E1-10"),
        // «(ТВ-2)».
        ("(ТВ-2)", "S2"),
        ("[TV-3]", "S3"),
        ("TB-1, x", "S1"),
        ("ТВ-4: x", "S4"),
        ("ТВ-4.", "S4"),
        ("ТВ-3 / x", "S3"),
        ("ТВ-3  [x", "S3"),
        ("ТВ-3 - x", "S3"),
        ("ТВ-3/x", "-"),
        ("ТВ-3 | x", "-"),
        ("ТВ-3", "-"),
        ("НТВ-2)", "-"),
        ("2ТВ-2)", "-"),
        ("ТВ-123)", "-"),
        // «[S02]».
        ("[S02]", "S2"),
        ("Title S02", "S2"),
        ("S02.x", "S2"),
        ("S02/x", "S2"),
        ("S02[x", "S2"),
        ("S02(x", "S2"),
        ("S02 x", "S2"),
        ("S02,", "-"),
        ("S02x", "-"),
        ("S02  Episode", "-"),
        ("S2000", "-"),
        ("5S02]", "-"),
        ("ſ02]", "-"),
        ("[S01-S03]", "S1-3"),
        ("[S01-05]", "S1-5"),
        ("S03-S01]", "S3"),
        ("S01-S03E", "-"),
        ("S01-x", "-"),
        ("S01-123]", "-"),
        // Формы ищутся по очереди, и затёртое поздней ранним уже не видно.
        ("Сезон ТВ-1: 5", "S1"),
        ("ТВ-2 S01 [x", "S1"),
        // Знак за сезоном затёрт вместе с ним: счёт без `[` уже не счёт.
        ("[S02] [16/16]", "S2 E1-16"),
        ("S02[16/16]", "S2"),
        // «1-19 из 24».
        ("[1-19 из 24]", "S1? E1-19"),
        ("(28 из 28)", "S1? E1-28"),
        ("5-8 Серии из 8", "S1? E5-8"),
        ("5 -- 8 из 8", "S1? E5-8"),
        ("5---8 из 8", "-"),
        ("8 серий из 9", "S1? E1-8"),
        // Возврат .NET: «серииз» — это «сери» и «из».
        ("8 серииз 9", "S1? E1-8"),
        ("8 сериз 9", "-"),
        ("8 серий 9", "-"),
        ("12+1 из 12+1", "S1? E1-12"),
        ("12 + 1 серия из 13", "S1? E1-12"),
        ("12+100 из 112", "S1? E1-12"),
        ("12+12345 из 13", "-"),
        ("12+1234 из 1300", "S1? E1-1234"),
        ("7 из >12", "S1? E1-7"),
        ("7 из > 12", "S1? E1-7"),
        ("7 из ~12", "-"),
        ("7 из восьми", "-"),
        ("1170 из 1200", "S1? E1-1170"),
        ("12345 из 5", "-"),
        ("1-12345 из 5", "-"),
        ("1.5 из 7", "-"),
        ("-5 из 7", "-"),
        ("0 серия из 13", "-"),
        ("2024 - 12 из 12", "-"),
        ("1 из 2, 3 из 4", "S1? E1"),
        ("(диск 2 из 4)", "-"),
        ("Диск  2 из 4", "-"),
        ("Диски 2 из 4", "-"),
        ("Disc2 из 4", "-"),
        ("DVD 2 из 4", "-"),
        ("Том. 2 из 4", "-"),
        ("Vol.2 из 4", "-"),
        ("Vol. 2 из 4", "-"),
        ("Атом 2 из 4", "S1? E1-2"),
        ("Диск . 2 из 4", "S1? E1-2"),
        // «28 эп.».
        ("[2023, TV, 28 эп.]", "S1? E1-28"),
        ("25ep", "S1? E1-25"),
        ("207-1180 эп.", "S1? E207-1180"),
        ("-28 эп", "S1? E1-28"),
        ("12345-28 эп", "S1? E1-28"),
        ("5-28-30 эп", "S1? E28-30"),
        ("1-12345 эп", "-"),
        ("28 эпизодов", "-"),
        ("28 eps", "-"),
        ("1.28 эп", "-"),
        ("12345 эп", "-"),
        ("1-5 из 8 [28 эп.]", "S1? E1-5"),
        ("[5/5] 28 эп.", "S1? E1-28"),
        // «[31/31]».
        ("[31/31]", "S1? E1-31"),
        ("[16+SP/20+sp]", "S1? E1-16"),
        ("[11/11] + SP", "S1? E1-11"),
        ("[11/11]+SP.", "S1? E1-11"),
        ("[11/11] + SP2", "E1-11"),
        ("[11/11] + SP\u{301}", "E1-11"),
        ("[11/11] + SP\u{200d}", "E1-11"),
        ("[11/11] + SP_", "E1-11"),
        ("[11/11] + SP𝟙", "S1? E1-11"),
        ("[11/11] + SPA", "S1? E1-11"),
        ("[11/11] SP", "E1-11"),
        ("[11+SP2/11]", "-"),
        ("[12/2021]", "-"),
        ("[1234/123]", "-"),
        ("[2003/2004]", "-"),
        ("[12/12", "-"),
        ("[12/x]", "-"),
        ("12/12]", "-"),
        ("S[10/10]P", "S1? E1-10"),
        // Следующая часть разделённого сезона.
        ("[ТВ-1, часть 2] (13 из 13)", "S1"),
        ("Часть2 (12 из 12)", "-"),
        ("Part 2 [12/12]", "-"),
        ("Cour 2: 12 эп", "-"),
        ("Часть 1 (12 из 12)", "S1? E1-12"),
        ("Части 1, часть 2 (12 из 12)", "S1? E1-12"),
        ("Часть 2-3 (12 из 12)", "S1? E1-12"),
        ("Часть 123 (12 из 12)", "S1? E1-12"),
        ("Parts 2 (12 из 12)", "S1? E1-12"),
        ("Запчасть 2 (12 из 12)", "S1? E1-12"),
        // Часть ищется до того, как затёрт счёт в скобках.
        ("Часть[12/12]2", "S1? E1-12"),
        // Не первый сезон по догадке.
        ("Все сезоны, 8 из 8", "E1-8"),
        ("Seasons 8 из 8", "E1-8"),
        ("Фильмы 1 из 2", "E1"),
        ("Спешл 1 из 2", "E1"),
        ("Спэшлы 1 из 2", "E1"),
        ("Specials 1 из 2", "E1"),
        ("OVA 1 из 2", "E1"),
        ("OAD 1 из 2", "E1"),
        ("ONA 1 из 2", "E1"),
        ("ОВА 1 из 2", "E1"),
        ("Movie 1 из 2", "E1"),
        ("SP1 1 из 2", "E1"),
        ("ТВ-1 1 из 2", "E1"),
        ("TV-12 | 1 из 2", "E1"),
        ("TB-1 1 из 2", "E1"),
        ("TV-3D 1 из 2", "S1? E1"),
        ("TV-x 1 из 2", "S1? E1"),
        ("NOVA 1 из 2", "S1? E1"),
        ("Movies 1 из 2", "S1? E1"),
        ("Межсезонье 1 из 2", "S1? E1"),
        // Пусто.
        ("", "-"),
        (" \t\u{a0}", "-"),
        ("Матрица (1999) BDRip 1080p", "-"),
    ] {
        assert_eq!(read(title), want, "{title:?}");
    }
}

/// Серии без «из» — отличие от C#.
#[test]
fn reads_tracker_forms() {
    for (title, want) in [
        // «Серия N».
        ("Ван Пис / One Piece — Серия 5", "S1? ~E5"),
        ("Ван Пис / One Piece — Серия 1170", "S1? ~E1170"),
        ("Дорама / Drama — Серии 01-12", "S1? ~E1-12"),
        ("X — Серии 1 – 12", "S1? ~E1-12"),
        ("X — СЕРИИ 1 — 12", "S1? ~E1-12"),
        ("Серии :  1-22 (Мэтт Гроунинг)", "S1? ~E1-22"),
        ("Серия5", "S1? ~E5"),
        ("Серия 0", "S1? ~E0"),
        ("Девушка на час 4 Сезон / 4th Season — Серия 2", "S4 ~E2"),
        (
            "Уборщица (The Cleaning Lady) Сезон 4 Серии 01-12 (HD1080p WEBRip)",
            "S4 ~E1-12",
        ),
        ("(сезон 2, серии 1-28 (14-41) из 36)", "S2 ~E1-28"),
        ("2 сезон серии 5", "S2 ~E5"),
        ("Серия 11700", "-"),
        ("Серия 1899", "S1? ~E1899"),
        ("Серия 1900", "-"),
        ("Серия 2100", "-"),
        ("Серия 2101", "S1? ~E2101"),
        ("Серия 5 - 2019", "S1? ~E5"),
        ("Серия 5 - 1080p", "S1? ~E5"),
        ("Серия 5 — Пролог", "S1? ~E5"),
        ("Серии 5-12345", "S1? ~E5"),
        ("Серия 1080p", "-"),
        ("Минисерия 5", "-"),
        ("Серию 5", "-"),
        ("Серий 5", "-"),
        ("Весенняя серия игр 5", "-"),
        ("3 серии 45 мин", "-"),
        ("3серии 45", "-"),
        ("3  серии 45", "-"),
        ("[3] серии 45", "S1? ~E45"),
        ("Серии 12-5", "-"),
        // «N-M серии».
        ("Масяня [1-187 серии] (2001-2025) DVDRip", "S1? ~E1-187"),
        ("Мост (1-8 серий) (2018)", "S1? ~E1-8"),
        ("1 — 8 серия", "S1? ~E1-8"),
        ("1–8серии", "S1? ~E1-8"),
        ("Чужестранка [8 сезон: 1-7 серии] (2026)", "S8 ~E1-7"),
        ("1-8 сериалов", "-"),
        ("1-8 серийный", "-"),
        ("1999-2101 серии", "-"),
        ("1-8 сери", "-"),
        ("8 серий", "-"),
        ("8 серии", "-"),
        ("2019-2020 серии", "-"),
        ("2019-20 серии", "-"),
        ("1-2019 серии", "-"),
        ("1-12345 серии", "-"),
        ("12345-8 серии", "-"),
        ("5.1-8 серии", "-"),
        ("1-2-8 серии", "-"),
        ("1–2–8 серии", "-"),
        ("1—2—8 серии", "-"),
        ("8-1 серии", "-"),
        // «[группа] … - N (1080p)».
        ("[SubsPlease] Sousou no Frieren - 29 (1080p)", "S1? ~E29"),
        ("[SubsPlease] Detective Conan - 1193 (1080p)", "S1? ~E1193"),
        (
            "[SubsPlease] Black Torch - 01-12 (1080p) [Batch]",
            "S1? ~E1-12",
        ),
        ("[SubsPlease] Kimi to Boku - 11v2 (1080p)", "S1? ~E11"),
        ("[SubsPlease] X - 01-12v10 (720p)", "S1? ~E1-12"),
        ("[SubsPlease] Link Click S3 - 08 (1080p)", "S3 ~E8"),
        (
            "[SubsPlease] 2.43 - Seiin Koukou Danshi Volley-bu - 10 (1080p)",
            "S1? ~E10",
        ),
        ("[SubsPlease] X - 2 - 12 (1080p)", "S1? ~E12"),
        (" [Группа] X -\t5  (480p)", "S1? ~E5"),
        ("X - 29 (1080p)", "-"),
        ("X [SubsPlease] - 29 (1080p)", "-"),
        ("[SubsPlease X - 29 (1080p)", "-"),
        ("[Sub - 5 (1080p)] X", "-"),
        ("[SubsPlease] X -29 (1080p)", "-"),
        ("[SubsPlease] X- 29 (1080p)", "-"),
        ("[SubsPlease] X — 29 (1080p)", "-"),
        ("[SubsPlease] X - 29(1080p)", "-"),
        ("[SubsPlease] X - 29 [1080p]", "-"),
        ("[SubsPlease] X - 29 (80p)", "-"),
        ("[SubsPlease] X - 29 (10800p)", "-"),
        ("[SubsPlease] X - 29 (1080i)", "-"),
        ("[SubsPlease] X - 29 (1080p WEB)", "-"),
        ("[SubsPlease] X - 29.5 (1080p)", "-"),
        ("[SubsPlease] X - 29v123 (1080p)", "-"),
        ("[SubsPlease] X - 2019 (1080p)", "-"),
        ("[SubsPlease] X - 1-2019 (1080p)", "-"),
        ("[SubsPlease] X - The Gold-Star Answer (1080p) [Batch]", "-"),
        // Последняя скобка после другой.
        (
            "Боевой петух / Niwatori Fighter / 2026 / [WEB-DL 1080p][HEVC][1-6]",
            "S1? ~E1-6",
        ),
        ("X / 2026 / [WEB-DL 1080p][AVC][1]", "S1? ~E1"),
        (
            "Дорохедоро 2 / Dorohedoro Season 2 / 2026 / [WEB-DL 1080p][HEVC][1-4]",
            "S2 ~E1-4",
        ),
        ("X [AVC][ 1 — 12 ] ", "S1? ~E1-12"),
        ("X [AVC] [1-6]", "-"),
        ("X [1-6]", "-"),
        ("X [AVC][1-6] RUS", "-"),
        ("X [AVC][1-6][HEVC]", "-"),
        ("X [AVC][1-6)", "-"),
        ("X [AVC][2019]", "-"),
        ("X [AVC][2017-2026]", "-"),
        // «(N-M)» в конце, можно с качеством за ним.
        ("Песнь ночных сов / Yofukashi no Uta (1-13)", "S1? ~E1-13"),
        (
            "Тоukutsu Оu / Dogulwang / Расхититель гробниц (1—8) [1080p]",
            "S1? ~E1-8",
        ),
        ("X (1) [720p]", "S1? ~E1"),
        ("X ( 1 – 8 )[480p] ", "S1? ~E1-8"),
        ("Youjo Senki II / Хроника [ТВ-2] (1—8) [1080p]", "S2 ~E1-8"),
        ("X (1-8) BDRip", "-"),
        ("X (1-8) [1080i]", "-"),
        ("X (1-8) [80p]", "-"),
        ("X (1-8) [10800p]", "-"),
        ("X (1-8) [1080p", "-"),
        ("X (1-8) [1080p] [720p]", "-"),
        ("X (1-8 [1080p]", "-"),
        ("X 1-8) [1080p]", "-"),
        ("X (2020)", "-"),
        ("X (2012-2014) [1080p]", "-"),
        ("X (8-1)", "-"),
        // Сезон — по тем же правилам, что и у форм C#.
        ("Двуличная сестренка Умару! OVA / Umaru-chan OVA (1)", "~E1"),
        (
            "Путь аса 2 / Diamond no Ace Second Season / [WEB-DL 1080p][AVC][1-3]",
            "~E1-3",
        ),
        ("Ван Пис Спешл 10 — Серия 2", "~E2"),
        (
            "Доктор Стоун. Часть 3 / Dr. Stone Part 3 / 2026 / [WEB-DL 1080p][AVC][1-3]",
            "-",
        ),
        ("X, часть 1 (1-12)", "S1? ~E1-12"),
        ("X (2 сезон, часть 2) (1-12)", "S2"),
        // Формы C# главнее.
        ("S02E03 — Серия 5", "=S2 E3"),
        ("X — Серия 5 [1-2 из 8]", "S1? E1-2"),
        ("X — Серия 5 из 8", "S1? E1-5"),
        ("[2 эп.] X (1-12)", "S1? E1-2"),
        ("X [12/12] (1-6)", "S1? E1-12"),
        // Между собой: сначала слово «серия», потом место в названии.
        ("Серия 3 [1-8 серии]", "S1? ~E3"),
        ("[G] X - 5 (1080p) 1-8 серии", "S1? ~E1-8"),
        ("[G] X - 5 (1080p) (3)", "S1? ~E5"),
    ] {
        assert_eq!(read(title), want, "{title:?}");
    }
}

/// `Filter_EmptyStoredSeasons_UsesTitle` из C#.
#[test]
fn title_decides_without_stored_seasons() {
    for (title, season, episode, want) in [
        (
            "Кухня /Kuchnia na Maksa /s01e01-20 /HD1080p WEBRip /Полный 1 сезон",
            1,
            Some(7),
            true,
        ),
        (
            "Кухня /Kuchnia na Maksa /s01e01-20 /HD1080p WEBRip /Полный 1 сезон",
            1,
            Some(21),
            false,
        ),
        (
            "Кухня /Kuchnia na Maksa /s01e01-20 /HD1080p WEBRip /Полный 1 сезон",
            2,
            None,
            false,
        ),
        (
            "Монолог фармацевта / Записки аптекаря / Kusuriya no Hitorigoto [03x02 из 24] (2026) WEBRip 1080p by ZaLmanVsk",
            3,
            Some(2),
            true,
        ),
        (
            "Монолог фармацевта / Записки аптекаря / Kusuriya no Hitorigoto [03x02 из 24] (2026) WEBRip 1080p by ZaLmanVsk",
            3,
            Some(3),
            false,
        ),
        (
            "Провожающая в последний путь Фрирен / Sousou no Frieren [S01] (2023) WEBRip 1080p от KORSARS",
            1,
            Some(5),
            true,
        ),
        (
            "Провожающая в последний путь Фрирен / Sousou no Frieren [S01] (2023) WEBRip 1080p от KORSARS",
            2,
            None,
            false,
        ),
        (
            "Провожающая в последний путь Фрирен / Sousou no Frieren [02x01-04 из 10] (2026) WEBRip 1080p от MoscowGolem",
            2,
            Some(2),
            true,
        ),
        (
            "Провожающая в последний путь Фрирен / Sousou no Frieren [02x01-04 из 10] (2026) WEBRip 1080p от MoscowGolem",
            2,
            Some(5),
            false,
        ),
        (
            "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
            1,
            Some(2),
            true,
        ),
        (
            "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
            1,
            Some(8),
            false,
        ),
        (
            "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
            2,
            None,
            false,
        ),
        (
            "Фрирен, провожаюшая в последний путь (2 сезон: 1-10 серии из 10) / Sousou no Frieren / 2026 / ЛМ (AniLiberty), СТ / WEB-DL (1080p)",
            2,
            Some(5),
            true,
        ),
        (
            "Фрирен, провожаюшая в последний путь (2 сезон: 1-10 серии из 10) / Sousou no Frieren / 2026 / ЛМ (AniLiberty), СТ / WEB-DL (1080p)",
            1,
            None,
            false,
        ),
        (
            "Мажор / Сезон: 2 / Серии: 1-12 из 12 (Николай Булыгин, Максим Полинский) [2016, детектив, криминал, WEBRip 1080p]",
            2,
            Some(3),
            true,
        ),
        (
            "Мажор / Сезон: 2 / Серии: 1-12 из 12 (Николай Булыгин, Максим Полинский) [2016, детектив, криминал, WEBRip 1080p]",
            3,
            None,
            false,
        ),
        (
            "Беспринципные (2026) WEBRip [H.265/2160p] [4K, SDR, 8-bit] (сезон 5, серии 1-8 из 8)",
            5,
            Some(3),
            true,
        ),
        (
            "Беспринципные (2026) WEBRip [H.265/2160p] [4K, SDR, 8-bit] (сезон 5, серии 1-8 из 8)",
            5,
            Some(9),
            false,
        ),
        (
            "Монолог травниці (Сезон 2) / Kusuriya no Hitorigoto (Season 2) (2025) WEBDLRip 1080p H.265 Ukr/Jap",
            2,
            Some(5),
            true,
        ),
        (
            "Останні з нас /The Last of Us /s02e01-07 /HD720p WEBRip Atmos /2-й сезон повністю (УКР.)",
            2,
            Some(3),
            true,
        ),
        (
            "Записки аптекаря (ТВ-2) / Kusuriya no Hitorigoto 2nd Season / The Apothecary Diaries Season 2 / Монолог фармацевта 2 [TV] [24 из 24] [RUS(int), JAP+Sub] [2025, драма, детектив, мистика, WEB-DL] [1080p]",
            2,
            Some(5),
            true,
        ),
        (
            "Записки аптекаря (ТВ-2) / Kusuriya no Hitorigoto 2nd Season / The Apothecary Diaries Season 2 / Монолог фармацевта 2 [TV] [24 из 24] [RUS(int), JAP+Sub] [2025, драма, детектив, мистика, WEB-DL] [1080p]",
            1,
            Some(5),
            false,
        ),
        (
            "Kusuriya no Hitorigoto (2025) | The Apothecary Diaries (2025) | Записки аптекаря [ТВ-2] [2025, TV, 24 эп.] WebRip 720p raw",
            2,
            Some(5),
            true,
        ),
        (
            "Атака титанов (ТВ-2) / Shingeki no Kyojin Season 2 / Attack on Titan 2nd Season [TV] [12 из 12] [JAP+Sub] [2017, приключения, триллер, фантастика, BDRip] [720p]",
            1,
            None,
            false,
        ),
        (
            "Shingeki no Kyojin: The Final Season (2022) / Атака титанов [ТВ-4, часть 2] (12 из 12) Complete [1080p]",
            4,
            None,
            true,
        ),
        (
            "Провожаюшая в последний путь Фрирен (TB-1) / Sousou no Frieren / Frieren: Beyond Journey's End [TV] [28 из 28] [RUS(int), JAP+Sub] [2023, драма, приключения, фэнтези, WEB-DL] [1080p]",
            1,
            Some(28),
            true,
        ),
        (
            "Провожаюшая в последний путь Фрирен / Sousou no Frieren / Frieren: Beyond Journey's End [TV] [1-9 из 28] [RUS(int), JAP+Sub] [2023, приключения, драма, фэнтези, сенен, WEB-DL] [1080p]",
            1,
            Some(5),
            true,
        ),
        (
            "Провожаюшая в последний путь Фрирен / Sousou no Frieren / Frieren: Beyond Journey's End [TV] [1-9 из 28] [RUS(int), JAP+Sub] [2023, приключения, драма, фэнтези, сенен, WEB-DL] [1080p]",
            1,
            Some(10),
            false,
        ),
        (
            "Sousou no Frieren / Фрирен (28 из 28) Complete [1080p]",
            1,
            Some(5),
            true,
        ),
        (
            "Sousou no Frieren | Frieren: Beyond Journey's End | Провожаюшая в последний путь Фрирен [2023, TV, 28 эп.] WebRip 720p raw",
            1,
            Some(5),
            true,
        ),
        (
            "Олдскул (1-17 из 17) (2025) WEBRip | AVC | Generalfilm | КПК",
            1,
            Some(2),
            true,
        ),
        (
            "Полицейский с Рублевки (2016) SATRip (серии 1-8 из 8)",
            1,
            Some(8),
            true,
        ),
        (
            "One Piece | Ван-Пис [1999, TV, 207-1180 эп.] WEBRip 1080p raw+rus",
            1,
            Some(1180),
            true,
        ),
        (
            "One Piece | Ван-Пис [1999, TV, 207-1180 эп.] WEBRip 1080p raw+rus",
            1,
            Some(206),
            false,
        ),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            1,
            None,
            true,
        ),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            1,
            Some(50),
            true,
        ),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            1,
            Some(51),
            false,
        ),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            2,
            None,
            false,
        ),
        (
            "Наследники / Sangsok Jadeul / The Heirs [15/20] [Южная Корея, 2013, комедия, романтика, школа, HDTVRip] [720p] [Южная Корея, DVO] (GREEN TEA)",
            1,
            Some(15),
            true,
        ),
        (
            "Наследники / Sangsok Jadeul / The Heirs [15/20] [Южная Корея, 2013, комедия, романтика, школа, HDTVRip] [720p] [Южная Корея, DVO] (GREEN TEA)",
            1,
            Some(16),
            false,
        ),
        (
            "Друзья-призраки / Ghost Friends (Kasaura Tomochika, Nagikawa Yoshiro, Tanaka Eiji)[10/10] [RAW] [JAP+Sub Rus] [Япония, 2009 г., романтика, фантастика, TVRip]",
            1,
            Some(3),
            true,
        ),
        (
            "Шерлок / Шерлок: Нерассказанные истории / Sherlock: Untold Stories [11/11] + SP [2019, детектив, WEBRip] [720p] DVO (KIRIANA & strOgg)",
            1,
            Some(11),
            true,
        ),
        (
            "Шерлок / Шерлок: Нерассказанные истории / Sherlock: Untold Stories [11/11] + SP [2019, детектив, WEBRip] [720p] DVO (KIRIANA & strOgg)",
            1,
            Some(12),
            false,
        ),
        (
            "Шерлок / Шерлок: Нерассказанные истории / Sherlock: Untold Stories [11/11] + SP [2019, детектив, WEBRip] [720p] DVO (KIRIANA & strOgg)",
            2,
            None,
            false,
        ),
        ("Сериал S[10/10]P", 1, Some(3), true),
        (
            "Сериал [16+SP/16+SP] [2016, HDTVRip] [RAW] [720p]",
            1,
            Some(16),
            true,
        ),
        (
            "Сериал [16+SP/16+SP] [2016, HDTVRip] [RAW] [720p]",
            2,
            None,
            false,
        ),
        (
            "Монолог фармацевта / Kusuriya no Hitorigoto / Записки аптекаря / The Apothecary Diaries (Норихиро Наганума) [TV] [1-19 из 24] [RUS(int), JAP+Sub] [2023, драма, детектив, исторический, WEB-DL] [1080p]",
            2,
            Some(5),
            false,
        ),
        (
            "Ore dake Level Up na Ken | Solo Leveling | Поднятие уровня в одиночку [2024, TV, 12 из 12] WEBRip 396p Raw+Rus",
            2,
            Some(3),
            false,
        ),
        (
            "Атака Титанов (фильмы) / Shingeki no Kyojin / Attack on Titan [Movie] [1 из 2] [RUS(int), JAP+Sub] [2014, драма, экшен, фэнтези, сенен, BDRip] [720p]",
            1,
            Some(1),
            false,
        ),
        (
            "Моя геройская академия OVA (1-2 серии из 2) / Boku no Hero Academia / 2016-2017 / ПМ, СТ / WEB-DL (1080p)",
            1,
            Some(1),
            false,
        ),
        (
            "Атака титанов / Вторжение титанов / Shingeki no Kyojin [Спешл 01 из 02] (2023) WEBRip 1080p от FortunaTV",
            1,
            Some(1),
            false,
        ),
        (
            "Атака титанов / Shingeki no Kyojin [TV] [Все сезоны, серии 87 из 87] [Без хардсаба] [RUS(int), JAP, Sub] [2013, Сенен, Экшен, Драма, Фэнтези, Детектив]",
            2,
            None,
            false,
        ),
        (
            "[SubsPlease] Kusuriya no Hitorigoto - 29 (1080p)",
            2,
            Some(5),
            false,
        ),
        (
            "Беспринципные (1-3 сезоны: 1-24 серии из 24) / 2020-2022 / РУ, СТ / WEB-DLRip",
            2,
            Some(5),
            true,
        ),
        (
            "Беспринципные (1-3 сезоны: 1-24 серии из 24) / 2020-2022 / РУ, СТ / WEB-DLRip",
            4,
            None,
            false,
        ),
        (
            "Записки аптекаря (Монолог фармацевта) (1-2 сезон: 1-48 серии из 48) / Kusuriya no Hitorigoto / 2023-2025 / 2 x ДБ, 5 x ЛМ, СТ / HEVC / BDRip (1080p)",
            2,
            Some(5),
            true,
        ),
        (
            "Записки аптекаря (Монолог фармацевта) (1-2 сезон: 1-48 серии из 48) / Kusuriya no Hitorigoto / 2023-2025 / 2 x ДБ, 5 x ЛМ, СТ / HEVC / BDRip (1080p)",
            3,
            None,
            false,
        ),
        (
            "Мажор / Сезон: 1-2 / Серии: 1-24 из 24 (Константин Статский, Николай Булыгин) [2014-2016, драма, криминал, WEBRip 1080p]",
            2,
            Some(20),
            true,
        ),
        (
            "Кухня [S01-S03] (2012-2014) WEB-DLRip, WEB-DLRip-AVC 720p",
            3,
            Some(4),
            true,
        ),
        (
            "Кухня [S01-S03] (2012-2014) WEB-DLRip, WEB-DLRip-AVC 720p",
            4,
            None,
            false,
        ),
        (
            "Во все тяжкие / Breaking Bad (2008-2012) BDRip [H.264] [сезон 1-4, полностью] [LostFilm]",
            4,
            Some(2),
            true,
        ),
        (
            "Во все тяжкие / Breaking Bad (2008-2012) BDRip [H.264] [сезон 1-4, полностью] [LostFilm]",
            5,
            None,
            false,
        ),
        (
            "Атака титанов / Вторжение титанов / Shingeki no Kyojin [01-04x01-75 из 87] (2013-2021) WEBRip 720p | StudioBand",
            3,
            Some(5),
            true,
        ),
        (
            "Железные Дороги Японии [seishun18kinkippu] / Japanese Railways (JR) [2008, любительское видео, CAMRip, 1920x1080]",
            19,
            None,
            false,
        ),
        ("Мажор (2025) (ПМ) [WEB-DL] [1080p]", 1, None, false),
        ("Эстафета 4x100", 4, None, false),
        ("Сериал [12х24 мин] (2020)", 12, None, false),
        ("BBC: Планета Земля (диск 2 из 4)", 1, None, false),
        ("Сериал [12/2021] WEBRip", 1, None, false),
        // В C# — `false`: «Серии: 1-22» без «из» там не форма.
        (
            "Симпсоны / The Simpsons / Серии: 1-22 (Мэтт Гроунинг, Дэвид Сильверман) [2003/2004, США, Комедия, Мультсериал, SATRip] MVO",
            1,
            None,
            true,
        ),
        (
            "Место встречи изменить нельзя (1979) WEBRip [VP9/2160p]",
            1,
            None,
            false,
        ),
        ("Сериал / Сезон 2 [16/16] [2016, HDTVRip]", 1, None, false),
        (
            "Сериал / Сезон 2 [16/16] [2016, HDTVRip]",
            2,
            Some(16),
            true,
        ),
        (
            "Сериал / Сезон 2 [16/16] [2016, HDTVRip]",
            2,
            Some(17),
            false,
        ),
        ("Сериал [S02] [16/16] [2016, HDTVRip]", 1, None, false),
        (
            "Секретные материалы (сезон 7, серии 1-22 из 22) ТВ-3",
            7,
            Some(5),
            true,
        ),
        (
            "Секретные материалы (сезон 7, серии 1-22 из 22) ТВ-3",
            3,
            None,
            false,
        ),
        (
            "Секретные материалы (сезон 7, серии 1-22 из 22) ТВ-3",
            1,
            None,
            false,
        ),
        ("Гинтама (ТВ-4: 1-51 из 51)", 4, Some(20), true),
        ("Гинтама (ТВ-4: 1-51 из 51)", 1, None, false),
        ("Сериал 01x05 Mindhunter", 1, Some(5), true),
        ("Фантом 1-8 из 8", 1, Some(3), true),
        (
            "Spy x Family (2022) / Семья шпиона [ТВ-1, часть 2] (13 из 13) Complete [1080p]",
            1,
            Some(20),
            true,
        ),
        ("Сериал (2 сезон, часть 2) [12/12]", 2, Some(20), true),
    ] {
        assert_eq!(
            passes(title, json!([]), season, episode),
            want,
            "{title} S{season} {episode:?}"
        );
        assert_eq!(passes(title, Value::Null, season, episode), want, "{title}");
        // `/api/v1.0/torrents` о серии не спрашивает.
        if episode.is_none() {
            assert_eq!(
                has_season(&release(title, Value::Null), season),
                want,
                "{title}"
            );
        }
    }
}

/// `Filter_StoredSeason_ChecksEpisodeInTitle` из C#: сохранён тот же сезон.
#[test]
fn stored_season_checks_the_episode_in_the_title() {
    for (title, season, episode, want) in [
        (
            "Ванпанчмен (1 сезон: 1-12 серии из 12) / One Punch Man / 2015 / ПМ (2X2) / HDRip",
            1,
            Some(5),
            true,
        ),
        (
            "Поднятие уровня в одиночку (2 сезон: 1-13 серии из 13) / Ore Dake Level Up na Ken / 2025 / ДБ (StudioBand) / WEBRip (1080p)",
            2,
            Some(13),
            true,
        ),
        (
            "Поднятие уровня в одиночку (2 сезон: 1-13 серии из 13) / Ore Dake Level Up na Ken / 2025 / ДБ (StudioBand) / WEBRip (1080p)",
            2,
            Some(14),
            false,
        ),
        (
            "Провожаюшая в последний путь Фрирен / Sousou no Frieren [01x01-13 из 28] (2023) WEBRip 1080p от KORSARS",
            1,
            Some(13),
            true,
        ),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            1,
            Some(50),
            true,
        ),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            1,
            Some(51),
            false,
        ),
        (
            "Ателье колдовских колпаков (1-13 серии из 13) / Tongari Boushi no Atelier / 2026 / ДБ (DEEP) / WEB-DLRip",
            2,
            Some(3),
            true,
        ),
        (
            "[uni] Дандадан / Dandadan [2TV][2024-2025, фантастика, приключения, комедия]",
            2,
            Some(4),
            true,
        ),
        (
            "Атака титанов (Вторжение Гигантов) (3 сезон. Часть 2: 1-10 серии из 10) / Shingeki no Kyojin / 2019 / ДБ (StudioBand) / WEB-DL (1080p)",
            3,
            Some(15),
            true,
        ),
        ("Сериал / 2024 - 12 из 12", 1, Some(5), true),
        ("Сериал (Сезон 3 из 5) [1-10 из 10]", 3, Some(5), true),
        (
            "Реинкарнация безработного (2 сезон: 0 серия из 13) / Mushoku Tensei: Isekai Ittara Honki Dasu / 2023 / ДБ, 3 x ЛМ, СТ / WEBRip (1080p)",
            2,
            Some(5),
            true,
        ),
    ] {
        assert_eq!(
            passes(title, json!([season]), season, episode),
            want,
            "{title} {episode:?}"
        );
    }
}

#[test]
fn stored_seasons_come_before_words() {
    let frieren = "Провожающая в последний путь Фрирен / Sousou no Frieren [02x01-04 из 10] (2026) WEBRip 1080p от MoscowGolem";
    // Сезон сохранён, но `02x01` в названии говорит о другом.
    assert!(!passes(frieren, json!([1, 2]), 1, Some(2)));
    assert!(passes(frieren, json!([1, 2]), 1, None));
    assert!(passes(frieren, json!([1, 2]), 2, Some(2)));
    assert!(!passes(
        "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
        json!([1]),
        2,
        None
    ));
    // «1, 2 сезон» читается как второй: слова не отменяют сохранённых сезонов.
    let major = "Мажор (1, 2 сезон: 1-24 серии из 24) / 2014-2016 / РУ / WEBRip";
    assert_eq!(read(major), "S2 E1-24");
    assert!(passes(major, json!([1, 2]), 1, Some(3)));
    assert!(passes(major, json!([1, 2]), 1, Some(99)));
    // Серия без «из» проверяется и у сохранённого сезона.
    let link = "[SubsPlease] Link Click S3 - 08 (1080p)";
    assert!(passes(link, json!([3]), 3, Some(8)));
    assert!(!passes(link, json!([3]), 3, Some(9)));
    // Числа строками и повторы — как их читает `as_int`; ноль — не сезон.
    assert!(passes("X", json!(["2", 2, 0]), 2, None));
    assert!(!passes("X S03", json!(["2"]), 3, None));
    assert!(passes("X S03", json!([0]), 3, None));
    assert!(passes("X S03", json!("2"), 3, None));
}

/// Нумерация серий в пачке сезонов сквозная, и по серии она не проверяется.
#[test]
fn a_pack_of_seasons_ignores_the_episode() {
    assert!(!passes("X 02x01-20", Value::Null, 2, Some(25)));
    assert!(passes("X 01-02x01-20", Value::Null, 2, Some(25)));
    assert!(passes("X 01-02x01-20", json!([1, 2]), 2, Some(25)));
}

#[test]
fn a_zero_season_filters_nothing() {
    for season in [0, -1] {
        assert!(passes("X [S02]", json!([2]), season, Some(5)));
    }
}

/// Сезон с 1900 — год ежедневной передачи: выдача не фильтруется.
#[test]
fn a_year_filters_nothing() {
    for title in ["Вечерний Ургант (24.12.2026)", "X [S02]", "X (1-12)"] {
        for season in [1900, 2026] {
            assert!(passes(title, Value::Null, season, None), "{title} {season}");
            assert!(passes(title, json!([2]), season, Some(5)), "{title}");
        }
        assert!(!passes(title, Value::Null, 1899, None), "{title}");
    }
}

/// `DropFirstSeasonGuess_EmptyStoredSeasons` из C#.
#[test]
fn text_season_drops_only_first_season_guesses() {
    let kept = |title: &str, season: i64, seasons: Value| {
        let mut items = vec![release(title, seasons)];
        drop_first_season_guess(&mut items, season);
        items.len() == 1
    };
    for (title, season, want) in [
        (
            "Solo Leveling / Ore dake Level Up na Ken / Поднятие уровня в одиночку (12 из 12) Complete [1080p]",
            2,
            false,
        ),
        (
            "Поднятие уровня в одиночку (1-4 серии из 12) / Ore Dake Level Up na Ken / 2024 / ДБ (StudioBand) / WEB-DLRip",
            2,
            false,
        ),
        (
            "Dan Da Dan | Дандадан [2024, TV, 12 из 12] WEBRip 720p raw",
            2,
            false,
        ),
        (
            "Записки аптекаря (Монолог фармацевта) (1-23 серии из 24) / Kusuriya no Hitorigoto / 2023-2024 / ЛМ (AniLibria), СТ / WEBRip (1080p)",
            2,
            false,
        ),
        (
            "Kingdom | Царство [2012, TV, 38 из 38] WEB-DL 1080p raw",
            2,
            false,
        ),
        (
            "One Piece | Ван-Пис [1999, TV, 207-1180 эп.] WEBRip 1080p raw+rus",
            21,
            true,
        ),
        (
            "Блич / Bleach [168-366 из 366] (2004-2012) HDTV 1080p | D | СВ-Дубль",
            2,
            true,
        ),
        ("Bleach / Блич [2004, TV, 342 из 366] DVDRip Raw", 2, true),
        ("Наруто / Naruto [220 из 220] | [AniDUB].rus", 3, true),
        (
            "Solo Leveling / Ore dake Level Up na Ken / Поднятие уровня в одиночку (12 из 12) Complete [1080p]",
            1,
            true,
        ),
        (
            "Клинок, рассекаюший демонов: Тренировка столпов (ТВ-4) / Kimetsu no Yaiba: Hashira Geiko hen / Demon Slayer: Kimetsu no Yaiba Hashira Training / Blade of Demon Destruction / Истребитель демонов [TV] [8 из 8] [RUS(int), JAP+Sub] [2024, приключения, фэнтези, сенэн, WEB-DL] [1080p]",
            5,
            true,
        ),
        (
            "Дандадан (ТВ-1) / Dan Da Dan / Dandadan / Dan Dadan (Ямасиро Фуга) [TV] [12 из 12] [RUS(ext), JAP+Sub] [2024, приключения, комедия, BDRemux] [1080p]",
            2,
            true,
        ),
        (
            "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
            2,
            true,
        ),
        ("[SubsPlease] Solo Leveling - 15 (1080p)", 2, true),
        (
            "[uni] Дандадан / Dandadan [2TV][2024-2025, фантастика, приключения, комедия]",
            2,
            true,
        ),
        ("Ван Пис / One Piece — Серия 1082 | [AniStar].rus", 2, true),
        (
            "Моя геройская академия OVA (1-2 серии из 2) / Boku no Hero Academia / 2016-2017 / ПМ, СТ / WEB-DL (1080p)",
            2,
            true,
        ),
        (
            "Атака титанов / Shingeki no Kyojin [TV] [Все сезоны, серии 87 из 87] [Без хардсаба] [RUS(int), JAP, Sub] [2013, Сенен, Экшен, Драма, Фэнтези, Детектив]",
            2,
            true,
        ),
    ] {
        assert_eq!(kept(title, season, Value::Null), want, "{title}");
    }
    // Сохранённый сезон — уже не догадка.
    assert!(kept(
        "Sousou no Frieren / Фрирен (28 из 28) Complete [1080p]",
        2,
        json!([1])
    ));
    // Формы наших парсеров второй сезон могут назвать одной цифрой.
    for title in [
        "Ангел по соседству 2 / Otonari no Tenshi-sama 2 / 2026 / [WEB-DL 1080p][HEVC][1-12]",
        "Заражение 3 / Kansen 3 (1-2)",
        "X — Серия 1",
        "X [1-8 серии]",
        "[SubsPlease] X - 01-12 (1080p) [Batch]",
    ] {
        assert!(title_has_season(title, 1), "{title}");
        assert!(kept(title, 2, Value::Null), "{title}");
    }
    // Граница длины сезона.
    assert!(!kept("X (52 из 52)", 2, Value::Null));
    assert!(kept("X (53 из 53)", 2, Value::Null));
    assert!(kept("X (2-12 из 12)", 2, Value::Null));
}

/// `TitleHasSeason` из C#.
#[test]
fn title_seasons() {
    for (title, season, want) in [
        (
            "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
            1,
            true,
        ),
        (
            "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
            2,
            false,
        ),
        (
            "Провожаюшая в последний путь Фрирен / Sousou no Frieren / Frieren: Beyond Journey's End [TV] [1-9 из 28] [RUS(int), JAP+Sub] [2023, приключения, драма, фэнтези, сенен, WEB-DL] [1080p]",
            1,
            true,
        ),
        (
            "Провожаюшая в последний путь Фрирен / Sousou no Frieren / Frieren: Beyond Journey's End [TV] [1-9 из 28] [RUS(int), JAP+Sub] [2023, приключения, драма, фэнтези, сенен, WEB-DL] [1080p]",
            2,
            false,
        ),
        (
            "Беспринципные (1-3 сезоны: 1-24 серии из 24) / 2020-2022 / РУ, СТ / WEB-DLRip",
            3,
            true,
        ),
        (
            "Sousou no Frieren (2026) / Фрирен [ТВ-2] (10 из 10) Complete [1080p]",
            2,
            true,
        ),
        // В C# — `false`: формы «- 28 (1080p)» там нет.
        ("[SubsPlease] Sousou no Frieren - 28 (1080p)", 1, true),
        ("[SubsPlease] Sousou no Frieren - 28 (1080p)", 2, false),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            1,
            true,
        ),
        (
            "Неукротимый: Повелитель Чэньцин / Магистр дьявольского культа / The Untamed / Mo Dao Zu Shi [50/50] [Китай, 2019, историческое фэнтези, броманс, HDTVRip] [720p] VO (SEOUL BAY)",
            2,
            false,
        ),
        ("Третий сезон 1-10 из 10", 5, false),
    ] {
        assert_eq!(title_has_season(title, season), want, "{title} S{season}");
    }
}

/// `AttrsFromResult` из C#.
#[test]
fn torznab_attributes() {
    for (title, season, episode) in [
        (
            "Монолог фармацевта / Записки аптекаря / Kusuriya no Hitorigoto [03x02 из 24] (2026) WEBRip 1080p by ZaLmanVsk",
            Some(3),
            Some(2),
        ),
        (
            "Холод [01х01-07 из 10] (2026) WEB-DLRip-AVC от Generalfilm",
            Some(1),
            None,
        ),
        (
            "Записки аптекаря (ТВ-2) / Kusuriya no Hitorigoto 2nd Season / The Apothecary Diaries Season 2 / Монолог фармацевта 2 [TV] [24 из 24] [RUS(int), JAP+Sub] [2025, драма, детектив, мистика, WEB-DL] [1080p]",
            Some(2),
            None,
        ),
        (
            "Провожающая в последний путь Фрирен / Sousou no Frieren [S01] (2023) WEBRip 1080p от KORSARS",
            Some(1),
            None,
        ),
        (
            "Беспринципные (1-3 сезоны: 1-24 серии из 24) / 2020-2022 / РУ, СТ / WEB-DLRip",
            None,
            None,
        ),
        (
            "Sousou no Frieren / Фрирен (28 из 28) Complete [1080p]",
            None,
            None,
        ),
        ("Эстафета 4x100", None, None),
    ] {
        assert_eq!(
            attrs(&release(title, Value::Null)),
            (season, episode),
            "{title}"
        );
    }
    // Отличие от C#: серия — и из форм наших парсеров.
    for (title, want) in [
        (
            "[SubsPlease] Link Click S3 - 08 (1080p)",
            (Some(3), Some(8)),
        ),
        (
            "Неуязвимый 4 сезон / Invincible TV-4 — Серия 8",
            (Some(4), Some(8)),
        ),
        ("Vinland Saga 2nd Season (1-24)", (Some(2), None)),
        ("Ван Пис / One Piece — Серия 5", (None, None)),
    ] {
        assert_eq!(attrs(&release(title, Value::Null)), want, "{title}");
    }
    let frieren = "Sousou no Frieren / Фрирен (28 из 28) Complete [1080p]";
    assert_eq!(attrs(&release(frieren, json!([1]))), (Some(1), None));
    assert_eq!(attrs(&release(frieren, json!([1, 1]))), (Some(1), None));
    assert_eq!(attrs(&release(frieren, json!([1, 2]))), (None, None));
    // Название главнее сохранённого; пачка сезонов в нём — сохранённый, если он один.
    assert_eq!(attrs(&release("X S02E07", json!([1]))), (Some(2), Some(7)));
    assert_eq!(attrs(&release("X [S01-S03]", json!([1]))), (Some(1), None));
    assert_eq!(attrs(&release("X S00E03", Value::Null)), (Some(0), Some(3)));
}

/// `SeasonFromText` из C# (`AllohaSearchParamsTests.cs`) и границы.
#[test]
fn season_at_the_end_of_a_query() {
    for (query, want) in [
        ("Solo Leveling S02", Some(2)),
        ("Solo Leveling s2 ", Some(2)),
        ("Solo Leveling S02E05", Some(2)),
        ("One Piece S21E1170", Some(21)),
        ("Дандадан (S02", Some(2)),
        ("S02", Some(2)),
        ("Dan S00", None),
        ("One Piece S01E11700", None),
        ("Solo Leveling S02E", None),
        ("Solo Leveling S002", None),
        ("Solo Leveling S2000", None),
        ("S01 Title", None),
        ("Solo Leveling S02 2025", None),
        ("Solo LevelingS02", None),
        ("ПацаныS02", None),
        ("Area 5S02", None),
        ("Solo Leveling 2 сезон", None),
        ("Solo Leveling", None),
        ("", None),
    ] {
        assert_eq!(season_from_text(query), want, "{query:?}");
    }
}

#[test]
fn a_merged_release_passes_by_any_of_its_records() {
    let mut t = release("Дандадан / Dan Da Dan [2025] WEBRip", Value::Null);
    let second = release("Дандадан (ТВ-2) / Dan Da Dan [TV] [12 из 12]", Value::Null);
    let third = release("Dan Da Dan", json!([3]));
    assert!(!matches(&t, 2, None));
    remember_merged(&mut t, &second);
    assert!(matches(&t, 2, None));
    assert!(!matches(&t, 3, None));
    remember_merged(&mut t, &third);
    assert!(matches(&t, 2, Some(12)));
    assert!(!matches(&t, 2, Some(13)));
    assert!(matches(&t, 3, Some(13)));
    assert!(!matches(&t, 1, None));
    // Своя запись слитой раздачи тоже в счёт.
    let mut t = release("X [S01]", Value::Null);
    remember_merged(&mut t, &second);
    assert!(matches(&t, 1, None));
    // Атрибуты — по тому названию, которое видит клиент.
    assert_eq!(attrs(&t), (Some(1), None));

    // Догадка о первом сезоне убирает раздачу, только если так читаются все записи.
    let guess = release("Дандадан (12 из 12)", Value::Null);
    let mut items = vec![guess.clone(), guess.clone()];
    remember_merged(&mut items[0], &second);
    remember_merged(&mut items[1], &release("Dan Da Dan [12/12]", Value::Null));
    drop_first_season_guess(&mut items, 2);
    assert_eq!(items.len(), 1);
    assert!(matches(&items[0], 2, None));
}

/// Названия приходят с трекеров, поэтому время разбора — линейное: 30 тысяч
/// символов — десятки миллисекунд, а квадратичный разбор шёл бы десятки секунд.
#[test]
fn hostile_titles_are_linear() {
    for part in [
        "[123+SP/123+SP[12/] + ]+SP",
        "s1 ",
        "s1-",
        "1x05-",
        "4x100 ",
        "1 ",
        "1 - ",
        "1-1 + 1 серии ",
        "том. 1 из ",
        "сезон",
        "сезон ",
        "часть ",
        "тв-1 ",
        "серия ",
        "серия : 1 - ",
        "1 - 8 ",
        "1 — ",
        " - 1",
        "- ",
        "][1 ",
        "(1 ",
        "( ",
        " ",
        "ы",
    ] {
        let long = part.repeat(30_000 / part.chars().count());
        for title in [
            long.clone(),
            format!("сезон{long}5"),
            format!("s1{long}e"),
            format!("1{long}из"),
            format!("[1/1]{long}+"),
            format!("{long}1 из 2"),
            format!("1{long}серии 1"),
            format!("[x]{long}(1080p)"),
            format!("[x][1{long}]"),
            format!("(1{long}) [1080p]{long}"),
        ] {
            let start = Instant::now();
            parse_title(&title);
            season_from_text(&title);
            let took = start.elapsed();
            assert!(took < Duration::from_secs(5), "{part:?}: {took:?}");
        }
    }
}

fn typed(title: &str, seasons: &[i64], kind: &str) -> Torrent {
    let Value::Object(t) = json!({"title": title, "seasons": seasons, "types": [kind]}) else {
        unreachable!()
    };
    t
}

#[test]
fn marks_for_sonarr() {
    let season = |s: &str| Some(SeriesMark::Season(s.into()));
    let absolute = |s: &str| Some(SeriesMark::Absolute(s.into()));
    for (title, seasons, kind, want) in [
        ("Клиника [1 сезон]", &[][..], "serial", season("S01")),
        ("Клиника (2009)", &[8], "serial", season("S08")),
        ("Клиника [S01-S03]", &[], "serial", season("S01-S03")),
        // Словами назван не каждый сезон, а сохранены все.
        ("Клиника 1, 2 сезон", &[1, 2], "serial", season("S01-S02")),
        ("Клиника 2 сезон", &[3], "serial", season("S02")),
        // `S01E05` главнее сохранённого.
        ("Клиника S02E05", &[1, 2], "serial", season("S02E05")),
        (
            "Клиника [02x05-07 из 12]",
            &[2],
            "serial",
            season("S02E05-E07"),
        ),
        ("Клиника [12 из 24]", &[], "serial", season("S01E01-E12")),
        ("Клиника [100x100]", &[], "serial", None),
        // Сквозной номер — только у аниме без сезона.
        ("Аниме [12 из 24]", &[], "anime", absolute("01-12")),
        ("Аниме — Серия 1127", &[], "anime", absolute("1127")),
        ("Аниме [12 из 24]", &[2], "anime", season("S02E01-E12")),
        ("Аниме (ТВ-2) [5 из 12]", &[], "anime", season("S02E01-E05")),
        ("Аниме (2024)", &[], "anime", None),
    ] {
        let t = typed(title, seasons, kind);
        assert_eq!(series_mark(&t), want, "{title} {seasons:?} {kind}");
    }
}

#[test]
fn an_absolute_episode() {
    let has = |title: &str, seasons: &[i64], episode| {
        let mut items = vec![typed(title, seasons, "anime")];
        filter_absolute(&mut items, episode);
        !items.is_empty()
    };
    assert!(has("Аниме [12 из 12]", &[], 12));
    assert!(!has("Аниме [12 из 12]", &[], 13));
    assert!(!has("Аниме (ТВ-1) [12 из 12]", &[1], 13));
    // Номер серии второго сезона сквозной или нет, решает клиент.
    assert!(has("Аниме (ТВ-2) [12 из 12]", &[2], 13));
    assert!(has("Аниме [S01]", &[1], 13));
    assert!(has("Аниме [S01-S02]", &[1, 2], 13));
    // Ни сезона, ни серий в названии: сезон мог быть сохранён.
    assert!(has("Аниме", &[1], 13));
    assert!(!has("Аниме (2024) BDRip", &[], 13));
}
