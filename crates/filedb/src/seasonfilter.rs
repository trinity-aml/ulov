//! Сезон и серия из названия раздачи и фильтр выдачи по ним — порт
//! `SeasonEpisodeFilter` из C#-оригинала (jacred-fdb, `895e033`, `20bd5f7`,
//! `ad9b726`). В jacred-go этого нет: Torznab объявляет `season` и `ep`, но не
//! смотрит на них, и Sonarr получает раздачи всех сезонов.
//!
//! Одного сохранённого поля `seasons` мало: `compute_seasons` знает только
//! `NxM`, `SN` и «N сезон» и не заполняет его у большинства аниме и
//! азиатских сериалов («(ТВ-2)», «[1-19 из 24]», «[50/50]»).
//!
//! Отличия от C#:
//! - Серии без «из» (`tracker_episodes`): «(1—10)», «[AVC][1-12]», «— Серия 5»,
//!   «- 29 (1080p)». Так названы раздачи anifilm, animelayer, aniliberty,
//!   anistar и subsplease (почти все эти названия собирает сам парсер). C# этих
//!   форм не знает, и с `season` эти трекеры исчезли бы из выдачи почти целиком,
//!   а jacred-go их отдавал.
//! - `season` от 1900 — год ежедневной передачи, и выдача не фильтруется.
//! - В `S01E1170` у серии до четырёх цифр, как и в текстовом запросе; в C# три.
//!
//! Шаблоны C# держатся на просмотре назад и вперёд и на возвратах, которых нет
//! у крейта `regex`, поэтому каждая форма разобрана вручную; сам шаблон — в её
//! комментарии. Почти все возвраты в них пустые: за `[0-9]{1,2}` всегда идёт
//! проверка «дальше не цифра» или символ, который цифрой быть не может, так что
//! годится только вся последовательность цифр целиком (`Text::number`). Где
//! возврат меняет ответ, это сказано отдельно. Проход линейный: форма смотрит
//! не дальше нескольких соседних отрезков пробелов, цифр и букв, а начинается
//! только с первой цифры или буквы отрезка.
//!
//! Как в .NET: регистр не важен, но `ſ` — не `s`; `\s` — `char.IsWhiteSpace`;
//! символ вне BMP — не буква (там это пара суррогатов). `İ` с `i` не
//! совпадает — так у .NET при инвариантной культуре.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::Torrent;
use crate::value::{as_int, as_string, as_string_slice};

/// Что сказано в названии о сезонах и сериях.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleInfo {
    /// Названные сезоны, по возрастанию.
    pub seasons: Vec<i64>,
    /// Первая и последняя серия.
    pub episodes: Option<(i64, i64)>,
    /// Серии названы, а сезон нет — считаем первым.
    pub first_season_by_default: bool,
    /// Сезон — из `S01E05` или `01x05`, а не из слов.
    pub by_episode_mark: bool,
    /// Серии — из формы без «из» (`tracker_episodes`).
    pub by_tracker_form: bool,
}

impl TitleInfo {
    fn has_season(&self, season: i64) -> bool {
        if self.seasons.is_empty() {
            self.first_season_by_default && season == 1
        } else {
            self.seasons.contains(&season)
        }
    }

    /// У нескольких сезонов нумерация серий сквозная, поэтому пачка сезонов по
    /// серии не проверяется.
    fn has_episode(&self, episode: i64) -> bool {
        self.seasons.len() > 1
            || self
                .episodes
                .is_none_or(|(first, last)| (first..=last).contains(&episode))
    }

    fn add_seasons(&mut self, (first, last): (i64, i64)) {
        self.seasons.extend(first..=last.max(first));
        self.seasons.sort_unstable();
        self.seasons.dedup();
    }

    /// Диапазон наоборот — не серии: «/ 2024 - 12 из 12», «0 серия из 13».
    fn set_episodes(&mut self, first: i64, last: i64) {
        if first <= last {
            self.episodes = Some((first, last));
        }
    }
}

/// Поле слитой раздачи: названия и `seasons` всех записей, из которых она
/// собрана. В ответы не попадает — их поля перечислены поимённо.
const MERGED: &str = "_merged";

/// Запоминает у слитой раздачи запись, которая в неё вливается. От дубля в
/// выдаче остаются только трекер и голоса, и раздача, у которой сезон назван
/// лишь у одного из трекеров, иначе не прошла бы фильтр.
pub(crate) fn remember_merged(entry: &mut Torrent, incoming: &Torrent) {
    let record = |t: &Torrent| {
        let mut r = Torrent::new();
        for key in ["title", "seasons"] {
            if let Some(v) = t.get(key) {
                r.insert(key.into(), v.clone());
            }
        }
        Value::Object(r)
    };
    let own = record(entry);
    let merged = entry
        .entry(MERGED)
        .or_insert_with(|| Value::Array(vec![own]));
    if let Value::Array(records) = merged {
        records.push(record(incoming));
    }
}

/// Подходит ли раздача или хоть одна из записей, слитых в неё.
fn any_record(t: &Torrent, check: impl Fn(&Torrent) -> bool) -> bool {
    match t.get(MERGED) {
        Some(Value::Array(records)) => records.iter().filter_map(Value::as_object).any(check),
        _ => check(t),
    }
}

/// Сохранённые сезоны раздачи; у одного сезона, записанного дважды, — без повтора.
fn stored_seasons(t: &Torrent) -> Vec<i64> {
    let mut out: Vec<i64> = match t.get("seasons") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| as_int(Some(v)))
            .filter(|n| *n > 0)
            .collect(),
        _ => Vec::new(),
    };
    out.dedup();
    out
}

/// Сохранён ли у раздачи один первый сезон.
pub(crate) fn only_first_season(t: &Torrent) -> bool {
    stored_seasons(t) == [1]
}

/// Сезон с этого номера — год: ежедневную передачу Sonarr ищет датой
/// (`season=2026&ep=12/24`). Год выпуска в названиях сезоном не считается, и
/// фильтр убрал бы всё, поэтому выдача остаётся как есть, как в jacred-go.
const FIRST_YEAR_SEASON: i64 = 1900;

/// `Filter`: только раздачи сезона `season` и, если задана, серии `episode`.
pub fn filter(items: &mut Vec<Torrent>, season: i64, episode: Option<i64>) {
    if (1..FIRST_YEAR_SEASON).contains(&season) {
        items.retain(|t| matches(t, season, episode));
    }
}

/// `Matches`: сохранённые сезоны главнее названия; без них сезон — из названия.
pub fn matches(t: &Torrent, season: i64, episode: Option<i64>) -> bool {
    any_record(t, |t| record_matches(t, season, episode))
}

fn record_matches(t: &Torrent, season: i64, episode: Option<i64>) -> bool {
    let title = as_string(t.get("title"));
    let stored = stored_seasons(t);
    if stored.is_empty() {
        return parse_title(&title).is_some_and(|r| {
            r.has_season(season) && episode.is_none_or(|episode| r.has_episode(episode))
        });
    }
    if !stored.contains(&season) {
        return false;
    }
    let Some(episode) = episode else {
        return true;
    };
    let Some(parsed) = parse_title(&title) else {
        return true;
    };
    // Словами сезоны бывают названы не все («1, 2 сезон»), поэтому сохранённые
    // сезоны перебивает только `S01E05` или `01x05`.
    if !parsed.seasons.is_empty() && !parsed.seasons.contains(&season) {
        return !parsed.by_episode_mark;
    }
    parsed.has_episode(episode)
}

/// Только раздачи с серией `episode` по сквозному номеру — так Sonarr ищет аниме.
/// Второй и следующие сезоны остаются: какой у серии сквозной номер, решает
/// клиент. Раздача без сезона и серий — не серия и не сезон (фильм, спешл).
pub fn filter_absolute(items: &mut Vec<Torrent>, episode: i64) {
    items.retain(|t| {
        any_record(t, |t| {
            parse_title(&as_string(t.get("title"))).map_or(!stored_seasons(t).is_empty(), |r| {
                r.seasons.iter().any(|s| *s > 1) || r.has_episode(episode)
            })
        })
    });
}

/// `/api/v1.0/torrents?season=`: сохранённые сезоны, а без них — название.
/// Серии там не спрашивают.
pub(crate) fn has_season(t: &Torrent, season: i64) -> bool {
    record_matches(t, season, None)
}

/// `DropFirstSeasonGuess`: сезон назван только в тексте запроса
/// (`q=Название S02`). Отбрасываются раздачи, которые приняты за первый сезон
/// лишь потому, что в них названы серии без сезона («(12 из 12) Complete»).
/// Раздача, где сезон назван, остаётся клиенту: у арок аниме нумерация сезонов
/// на трекере и у клиента разная. Остаётся и раздача с формой наших парсеров:
/// второй сезон в ней бывает назван одной цифрой («… 2 / 2026 / […][1-12]»), и
/// первым его считать нельзя.
pub fn drop_first_season_guess(items: &mut Vec<Torrent>, season: i64) {
    if season > 1 {
        items.retain(|t| any_record(t, |t| !is_first_season_guess(t)));
    }
}

/// Длиннее сезон не бывает: «Наруто [220 из 220]» — сквозная нумерация
/// долгого сериала, и её, как и «207-1180 эп.», разбирает клиент.
const MAX_GUESSED_SEASON_EPISODES: i64 = 52;

fn is_first_season_guess(t: &Torrent) -> bool {
    stored_seasons(t).is_empty()
        && parse_title(&as_string(t.get("title"))).is_some_and(|r| {
            r.first_season_by_default
                && !r.by_tracker_form
                && r.episodes
                    .is_some_and(|(first, last)| first == 1 && last <= MAX_GUESSED_SEASON_EPISODES)
        })
}

/// `TitleHasSeason`: назван ли в названии сезон `season` (или только серии, а
/// `season` — первый).
pub fn title_has_season(title: &str, season: i64) -> bool {
    parse_title(title).is_some_and(|r| r.has_season(season))
}

/// `AttrsFromResult`: атрибуты Torznab `season` и `episode`. Сезон — из
/// названия, если он там один, иначе сохранённый, если он один. Пачка сезонов
/// и диапазон серий выдали бы себя за один из них, поэтому у них атрибута нет.
pub fn attrs(t: &Torrent) -> (Option<i64>, Option<i64>) {
    if let Some(parsed) = parse_title(&as_string(t.get("title")))
        && let [season] = parsed.seasons[..]
    {
        let episode = parsed.episodes.filter(|(first, last)| first == last);
        return (Some(season), episode.map(|(first, _)| first));
    }
    match stored_seasons(t)[..] {
        [season] => (Some(season), None),
        _ => (None, None),
    }
}

/// Сезон и серии раздачи, как их пишут в названиях, которые читает Sonarr.
#[derive(Debug, PartialEq, Eq)]
pub enum SeriesMark {
    /// `S01`, `S01E05`, `S01E01-E12`, `S01-S03`.
    Season(String),
    /// Аниме без сезона — сквозной номер: `1127`, `01-12`.
    Absolute(String),
}

/// `None` — у раздачи нет ни сезона, ни серий.
pub fn series_mark(t: &Torrent) -> Option<SeriesMark> {
    let parsed = parse_title(&as_string(t.get("title"))).unwrap_or_default();
    let stored = stored_seasons(t);
    // Словами названы бывают не все сезоны («1, 2 сезон»).
    let seasons = if parsed.by_episode_mark || parsed.seasons.len() >= stored.len() {
        &parsed.seasons
    } else {
        &stored
    };
    let episodes = |dash: &str| {
        let (first, last) = parsed.episodes?;
        Some(if first == last {
            format!("{first:02}")
        } else {
            format!("{first:02}{dash}{last:02}")
        })
    };
    let one = |season: i64| {
        let episodes = episodes("-E").map_or(String::new(), |e| format!("E{e}"));
        SeriesMark::Season(format!("S{season:02}{episodes}"))
    };
    match seasons[..] {
        [] => {
            let absolute = episodes("-")?;
            let types = as_string_slice(t.get("types")).unwrap_or_default();
            Some(if types.iter().any(|x| x == "anime") {
                SeriesMark::Absolute(absolute)
            } else {
                one(1)
            })
        }
        [season] => Some(one(season)),
        [first, .., last] => Some(SeriesMark::Season(format!("S{first:02}-S{last:02}"))),
    }
}

/// `SeasonFromText`: сезон из `S02` или `S02E05` в конце текстового запроса —
/// так его шлёт клиент без параметра `season` (AIOStreams). Не `S2000` и не
/// «S01 Title»: подсказка должна быть однозначной.
/// `(?<![\p{L}0-9])S(?<season>[0-9]{1,2})(?:E[0-9]{1,4})?\s*$`
pub fn season_from_text(query: &str) -> Option<i64> {
    let t = Text::new(query.trim());
    (0..t.len()).find_map(|i| {
        if t.before(i, is_letter) || t.before(i, is_digit) {
            return None;
        }
        let (season, end) = t.number(t.word(i, "s")?, 1..=2)?;
        let with_episode = t.word(end, "e").and_then(|p| t.number(p, 1..=4));
        let end = with_episode.map_or(end, |(_, end)| end);
        (end == t.len() && season > 0).then_some(season)
    })
}

/// `ParseTitle`. `None` — в названии нет ни сезона, ни серий.
pub fn parse_title(title: &str) -> Option<TitleInfo> {
    let mut t = Text::new(title);
    let mut info = TitleInfo::default();

    if let Some(mark) = t.find(sxx_exx).or_else(|| t.find_nxnn()) {
        info.add_seasons(mark.seasons);
        info.by_episode_mark = true;
        let last = mark.last_episode.unwrap_or(mark.episode);
        info.set_episodes(mark.episode, last.max(mark.episode));
        return Some(info);
    }

    // Порядок форм важен: найденное затирается пробелами, чтобы «2 сезон» не
    // прочёлся ещё раз как «сезон 1-10», а номер сезона — как номер серии.
    for form in [
        ordinal_season,
        number_season,
        season_number,
        tv_season,
        s_season,
    ] {
        t.blank_all(form, |seasons| info.add_seasons(seasons));
    }

    // Счёт в скобках затирается: «+SP» в нём — серии вместе со спешлом, а не
    // сам спешл (`no_season_one_guess`).
    let mut bracketed = None;
    let episodes = t
        .find(episodes_of)
        .or_else(|| t.find(episode_count))
        .or_else(|| {
            let (last, start, end) = t.find(bracketed_count)?;
            bracketed = Some((start, end));
            Some((1, last))
        });
    let by_tracker_form = episodes.is_none();
    if let Some((first, last)) = episodes.or_else(|| tracker_episodes(&t))
        && !t.find(later_part).is_some_and(|part| part >= 2)
    {
        info.set_episodes(first, last);
        info.by_tracker_form = by_tracker_form;
    }

    if info.seasons.is_empty() {
        info.episodes?;
        if let Some((start, end)) = bracketed {
            t.blank(start, end);
        }
        info.first_season_by_default = t.find(no_season_one_guess).is_none();
    }
    Some(info)
}

fn is_digit(c: char) -> bool {
    c.is_ascii_digit()
}

/// `\p{L}` .NET (см. модуль).
fn is_letter(c: char) -> bool {
    static LETTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{L}$").unwrap());
    match c {
        '\0'..='\x7f' => c.is_ascii_alphabetic(),
        // Почти все буквы названий — без обращения к таблице Unicode.
        '\u{0410}'..='\u{044f}' => true,
        '\u{10000}'.. => false,
        _ => LETTER.is_match(c.encode_utf8(&mut [0; 4])),
    }
}

/// Символ слова для `\b` .NET: `\w` и два соединителя нулевой ширины.
fn is_word(c: char) -> bool {
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{Mn}\p{Nd}\p{Pc}\u{200c}\u{200d}]$").unwrap());
    u32::from(c) <= 0xffff && WORD.is_match(c.encode_utf8(&mut [0; 4]))
}

/// Название посимвольно, ASCII и русские буквы — в нижнем регистре: других в
/// шаблонах нет, а остальным регистр менять нельзя (`ſ`, `İ`).
struct Text(Vec<char>);

impl Text {
    fn new(s: &str) -> Text {
        Text(
            s.chars()
                .map(|c| match c {
                    'А'..='Я' => c.to_lowercase().next().unwrap_or(c),
                    _ => c.to_ascii_lowercase(),
                })
                .collect(),
        )
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    /// Подходит ли символ на месте `i`; за концом названия — нет.
    fn is(&self, i: usize, class: fn(char) -> bool) -> bool {
        self.0.get(i).copied().is_some_and(class)
    }

    fn is_any(&self, i: usize, set: &str) -> bool {
        self.0.get(i).is_some_and(|c| set.contains(*c))
    }

    /// Подходит ли символ перед `i`; у начала названия — нет.
    fn before(&self, i: usize, class: fn(char) -> bool) -> bool {
        i > 0 && self.is(i - 1, class)
    }

    /// Конец отрезка символов класса с места `i`.
    fn skip(&self, mut i: usize, class: fn(char) -> bool) -> usize {
        while self.is(i, class) {
            i += 1;
        }
        i
    }

    fn spaces(&self, i: usize) -> usize {
        self.skip(i, char::is_whitespace)
    }

    /// Начало отрезка пробелов, который кончается перед `i`.
    fn spaces_before(&self, mut i: usize) -> usize {
        while self.before(i, char::is_whitespace) {
            i -= 1;
        }
        i
    }

    /// Конец слова `word`, если оно стоит на месте `i`.
    fn word(&self, i: usize, word: &str) -> Option<usize> {
        let mut end = i;
        for c in word.chars() {
            if self.0.get(end) != Some(&c) {
                return None;
            }
            end += 1;
        }
        Some(end)
    }

    fn any_word(&self, i: usize, words: &[&str]) -> Option<usize> {
        words.iter().find_map(|w| self.word(i, w))
    }

    /// Число, за которым нет ещё одной цифры, и его конец. `len` — сколько в
    /// нём может быть цифр.
    fn number(&self, i: usize, len: std::ops::RangeInclusive<usize>) -> Option<(i64, usize)> {
        let (mut n, mut end) = (0, i);
        while let Some(d) = self.0.get(end).and_then(|c| c.to_digit(10)) {
            if end - i == *len.end() {
                return None;
            }
            n = n * 10 + i64::from(d);
            end += 1;
        }
        (end - i >= *len.start()).then_some((n, end))
    }

    /// Первое совпадение формы.
    fn find<T>(&self, form: impl Fn(&Text, usize) -> Option<T>) -> Option<T> {
        (0..self.len()).find_map(|i| form(self, i))
    }

    fn blank(&mut self, start: usize, end: usize) {
        self.0[start..end].fill(' ');
    }

    /// `Regex.Replace` на пробелы: совпадения не перекрываются и ищутся в
    /// тексте, каким он был до замены.
    fn blank_all(&mut self, form: SeasonForm, mut found: impl FnMut((i64, i64))) {
        let mut spans = Vec::new();
        let mut i = 0;
        while i < self.len() {
            match form(self, i) {
                Some((seasons, end)) => {
                    found(seasons);
                    spans.push((i, end));
                    i = end;
                }
                None => i += 1,
            }
        }
        for (start, end) in spans {
            self.blank(start, end);
        }
    }

    /// `FirstNxnn`: у трёхзначной серии сезон из двух цифр (`01x100`), иначе
    /// это «Эстафета 4x100» — тогда ищем дальше, за этим совпадением.
    fn find_nxnn(&self) -> Option<Mark> {
        let mut from = 0;
        while from < self.len() {
            let (mark, relay, end) = (from..self.len()).find_map(|i| nxnn(self, i))?;
            if !relay {
                return Some(mark);
            }
            from = end;
        }
        None
    }
}

/// `S01E05` или `01x05`.
struct Mark {
    seasons: (i64, i64),
    episode: i64,
    last_episode: Option<i64>,
}

/// Форма сезона: первый и последний сезон и конец совпадения.
type SeasonForm = fn(&Text, usize) -> Option<((i64, i64), usize)>;

/// Конец диапазона серий: `(?<last>[0-9]{1,3})(?![0-9pi])`. Не разрешение
/// (`S01E01-720p`, `-720i`). `digits` — сколько в нём может быть цифр.
fn last_episode(t: &Text, i: usize, digits: usize) -> Option<(i64, usize)> {
    t.number(i, 1..=digits)
        .filter(|&(_, end)| !t.is_any(end, "pi"))
}

/// Год, а не номер серии.
fn is_year(n: i64) -> bool {
    (1900..=2100).contains(&n)
}

/// `S01E05`, `S01E01-04`, `S01E01-E04`, `s01e01-20`.
/// `(?<![0-9])s(?<season>[0-9]{1,2})[\s._-]*e(?<episode>[0-9]{1,3})(?:-(?:s[0-9]{1,2})?e?(?<last>[0-9]{1,3})(?![0-9pi]))?(?![0-9])`
/// Отличие от C#: у серий до четырёх цифр (`S01E1170`), но конец диапазона — не
/// год (`S01E05-2019`).
fn sxx_exx(t: &Text, i: usize) -> Option<Mark> {
    if t.before(i, is_digit) {
        return None;
    }
    let (season, end) = t.number(t.word(i, "s")?, 1..=2)?;
    let e = t.skip(end, |c| c.is_whitespace() || matches!(c, '.' | '_' | '-'));
    let (episode, end) = t.number(t.word(e, "e")?, 1..=4)?;
    let last = t.word(end, "-").and_then(|p| {
        let tail = |p: usize| {
            let (last, _) = last_episode(t, t.word(p, "e").unwrap_or(p), 4)?;
            (!is_year(last)).then_some(last)
        };
        let Some(s) = t.word(p, "s") else {
            return tail(p);
        };
        // Здесь возврат меняет ответ: в «S01E01-S02» нет второй серии, и .NET
        // отдаёт сезону одну цифру, а вторую — серии (S0, 2).
        [2, 1]
            .into_iter()
            .filter(|&digits| (s..s + digits).all(|k| t.is(k, is_digit)))
            .find_map(|digits| tail(s + digits))
    });
    Some(Mark {
        seasons: (season, season),
        episode,
        last_episode: last,
    })
}

/// `01x05`, `01х01-07` (кириллическая «х»), `01-04x01-75` (сезоны 1–4); не
/// длительность («12х24 мин»). Ещё — «эстафета» ли это (см. `find_nxnn`) и
/// конец совпадения.
/// `(?<![0-9])(?<season>[0-9]{1,2})(?:-(?<seasonLast>[0-9]{1,2}))?[xх](?<episode>[0-9]{2,3})(?:-(?<last>[0-9]{1,3})(?![0-9pi]))?(?![0-9])(?!\s*(?:мин|min)(?:ут\p{L}*|utes?)?\.?(?!\p{L}))`
fn nxnn(t: &Text, i: usize) -> Option<(Mark, bool, usize)> {
    if t.before(i, is_digit) {
        return None;
    }
    let (season, season_end) = t.number(i, 1..=2)?;
    let (season_last, x) = last_season(t, season_end).unwrap_or((season, season_end));
    let x_end = t.any_word(x, &["x", "х"])?;
    let (episode, episode_end) = t.number(x_end, 2..=3)?;
    // «01x05-07 мин» — серия 5: диапазон отброшен, а перед «-07 мин» длительности нет.
    let range = t
        .word(episode_end, "-")
        .and_then(|p| last_episode(t, p, 3))
        .filter(|&(_, end)| !is_minutes(t, end));
    let (last_episode, end) = match range {
        Some((last, end)) => (Some(last), end),
        None if is_minutes(t, episode_end) => return None,
        None => (None, episode_end),
    };
    let mark = Mark {
        seasons: (season, season_last),
        episode,
        last_episode,
    };
    let relay = episode_end - x_end == 3 && season_end - i == 1;
    Some((mark, relay, end))
}

/// `\s*(?:мин|min)(?:ут\p{L}*|utes?)?\.?(?!\p{L})`: «24 мин.», «24 минуты»,
/// «24 minutes», но не «24 Миньона».
fn is_minutes(t: &Text, i: usize) -> bool {
    let Some(end) = t.any_word(t.spaces(i), &["мин", "min"]) else {
        return false;
    };
    let ends_word = |i: usize| !t.is(i, is_letter);
    // «ут» забирает все буквы, какие есть, и конец слова за ним всегда.
    t.word(end, "ут").is_some()
        || ends_word(end)
        || ["ute", "utes"]
            .iter()
            .any(|w| t.word(end, w).is_some_and(ends_word))
}

/// `-(?<seasonLast>[0-9]{1,2})`.
fn last_season(t: &Text, i: usize) -> Option<(i64, usize)> {
    t.number(t.word(i, "-")?, 1..=2)
}

/// «2nd Season».
/// `(?<![0-9])(?<season>[0-9]{1,2})(?:st|nd|rd|th)\s+season`
fn ordinal_season(t: &Text, i: usize) -> Option<((i64, i64), usize)> {
    if t.before(i, is_digit) {
        return None;
    }
    let (season, end) = t.number(i, 1..=2)?;
    let suffix = t.any_word(end, &["st", "nd", "rd", "th"])?;
    let word = t.spaces(suffix);
    let end = t.word(word, "season")?;
    (word > suffix).then_some(((season, season), end))
}

/// «2 сезон», «1-3 сезоны», «2-й сезон».
/// `(?<![0-9])(?<season>[0-9]{1,2})(?:-(?<seasonLast>[0-9]{1,2}))?(?:-?й)?\s*сезон`
fn number_season(t: &Text, i: usize) -> Option<((i64, i64), usize)> {
    if t.before(i, is_digit) {
        return None;
    }
    let (season, end) = t.number(i, 1..=2)?;
    let (last, end) = last_season(t, end).unwrap_or((season, end));
    let end = t.any_word(end, &["-й", "й"]).unwrap_or(end);
    Some(((season, last), t.word(t.spaces(end), "сезон")?))
}

/// «Сезон: 4», «сезон 5», «Сезоны 1-3», «Season 2»; не серии («Третий сезон
/// 1-10 из 10»).
/// `(?<!\p{L})(?:сезон\p{L}*|season)\s*[:№]?\s*(?<season>[0-9]{1,2})(?:-(?<seasonLast>[0-9]{1,2})(?!\s*из))?(?![0-9]|-(?!й))`
fn season_number(t: &Text, i: usize) -> Option<((i64, i64), usize)> {
    if t.before(i, is_letter) {
        return None;
    }
    let word = match t.word(i, "сезон") {
        Some(end) => t.skip(end, is_letter),
        None => t.word(i, "season")?,
    };
    let mark = t.spaces(word);
    let number = t.spaces(t.any_word(mark, &[":", "№"]).unwrap_or(mark));
    let (season, end) = t.number(number, 1..=2)?;
    let ends = |i: usize| t.word(i, "-").is_none_or(|p| t.is_any(p, "й"));
    let range =
        last_season(t, end).filter(|&(_, end)| t.word(t.spaces(end), "из").is_none() && ends(end));
    match range {
        Some((last, end)) => Some(((season, last), end)),
        None => ends(end).then_some(((season, season), end)),
    }
}

/// Аниме: «(ТВ-2)», «[TV-3]», «(TB-1)», «ТВ-3 / …»; не телеканал в конце
/// («… из 22) ТВ-3»).
/// `(?<![\p{L}0-9])(?:тв|tv|tb)-(?<season>[0-9]{1,2})(?=[)\],:.]|\s+[/\[-])`
fn tv_season(t: &Text, i: usize) -> Option<((i64, i64), usize)> {
    if t.before(i, is_letter) || t.before(i, is_digit) {
        return None;
    }
    let (season, end) = t.number(t.any_word(i, &["тв-", "tv-", "tb-"])?, 1..=2)?;
    let next = t.spaces(end);
    (t.is_any(end, ")],:.") || (next > end && t.is_any(next, "/[-")))
        .then_some(((season, season), end))
}

/// `[S02]`, `[S01-S03]`, `[S01-05]`. Совпадение берёт и знак за сезоном.
/// `(?<![0-9])s(?<season>[0-9]{1,2})(?:-s?(?<seasonLast>[0-9]{1,2}))?(?![0-9]|\s*e)(?:\s|\.|\]|/|$|[[(])`
fn s_season(t: &Text, i: usize) -> Option<((i64, i64), usize)> {
    if t.before(i, is_digit) {
        return None;
    }
    let (season, end) = t.number(t.word(i, "s")?, 1..=2)?;
    let (last, end) = t
        .word(end, "-")
        .and_then(|p| t.number(t.word(p, "s").unwrap_or(p), 1..=2))
        .unwrap_or((season, end));
    if t.word(t.spaces(end), "e").is_some() {
        return None;
    }
    if end == t.len() {
        return Some(((season, last), end));
    }
    (t.is(end, char::is_whitespace) || t.is_any(end, ".]/[(")).then_some(((season, last), end + 1))
}

/// «[1-19 из 24]», «(28 из 28)», «1-8 серии из 8», «[12+1 из 12+1]»,
/// «[1-7 из >12]»: первая и последняя серия; «N из K» — серии 1–N.
/// `(?<![0-9.-])(?<!(?<!\p{L})(?:диск|disc|dvd|том|vol)\p{L}*\.?\s*)(?:(?<first>[0-9]{1,4})\s*-{1,2}\s*)?(?<last>[0-9]{1,4})(?:\s*\+\s*[0-9]{1,3})?\s*(?:сери\p{L}*\s*)?из\s*>?\s*[0-9]`
fn episodes_of(t: &Text, i: usize) -> Option<(i64, i64)> {
    if t.before(i, |c| is_digit(c) || matches!(c, '.' | '-')) {
        return None;
    }
    let (number, end) = t.number(i, 1..=4)?;
    let range = t.word(t.spaces(end), "-").and_then(|p| {
        let p = t.spaces(t.word(p, "-").unwrap_or(p));
        let (last, end) = t.number(p, 1..=4)?;
        is_of(t, end).then_some((number, last))
    });
    let episodes = range.or_else(|| is_of(t, end).then_some((1, number)))?;
    (!after_disc(t, i)).then_some(episodes)
}

/// `(?:\s*\+\s*[0-9]{1,3})?\s*(?:сери\p{L}*\s*)?из\s*>?\s*[0-9]`
fn is_of(t: &Text, i: usize) -> bool {
    let plus = t
        .word(t.spaces(i), "+")
        .and_then(|p| t.number(t.spaces(p), 1..=3));
    let i = t.spaces(plus.map_or(i, |(_, end)| end));
    let total = |i: usize| {
        let end = t.spaces(i);
        t.is(t.spaces(t.word(end, ">").unwrap_or(end)), is_digit)
    };
    let of = |i: usize| t.word(i, "из").is_some_and(total);
    match t.word(i, "сери") {
        // `\p{L}*` возвращает буквы: «8 серииз 8» читается как «8 сери из 8».
        Some(stem) => {
            let end = t.skip(stem, is_letter);
            of(t.spaces(end)) || (end >= stem + 2 && of(end - 2))
        }
        None => of(i),
    }
}

/// Номер диска или тома, а не серия: «(диск 2 из 4)», «Vol. 1 из 3».
/// `(?<!\p{L})(?:диск|disc|dvd|том|vol)\p{L}*\.?\s*` перед `i`.
fn after_disc(t: &Text, mut i: usize) -> bool {
    i = t.spaces_before(i);
    if t.before(i, |c| c == '.') {
        i -= 1;
    }
    while t.before(i, is_letter) {
        i -= 1;
    }
    t.any_word(i, &["диск", "disc", "dvd", "том", "vol"])
        .is_some()
}

/// «[2023, TV, 28 эп.]», «[2019, TV, 25 ep]», «[1999, TV, 207-1180 эп.]».
/// `(?<![0-9.])(?:(?<first>[0-9]{1,4})-)?(?<last>[0-9]{1,4})\s*(?:эп|ep)(?!\p{L})`
fn episode_count(t: &Text, i: usize) -> Option<(i64, i64)> {
    if t.before(i, |c| is_digit(c) || c == '.') {
        return None;
    }
    let (number, end) = t.number(i, 1..=4)?;
    let (first, last, end) = match t.word(end, "-") {
        Some(p) => {
            let (last, end) = t.number(p, 1..=4)?;
            (number, last, end)
        }
        None => (1, number, end),
    };
    let end = t.any_word(t.spaces(end), &["эп", "ep"])?;
    (!t.is(end, is_letter)).then_some((first, last))
}

/// Азиатские сериалы rutracker: «[31/31]», «[15/20]», «[16+SP/16+SP]»,
/// «[11/11] + SP» — серии 1–N; не год («[12/2021]»). Последняя серия и место.
/// `\[(?<last>[0-9]{1,3})(?:\+SP)?/[0-9]{1,3}(?:\+SP)?\](?:\s*\+\s*SP\b)?`
fn bracketed_count(t: &Text, i: usize) -> Option<(i64, usize, usize)> {
    let special = |i: usize| t.word(i, "+sp").unwrap_or(i);
    let (last, end) = t.number(t.word(i, "[")?, 1..=3)?;
    let (_, end) = t.number(t.word(special(end), "/")?, 1..=3)?;
    let end = t.word(special(end), "]")?;
    let tail = t
        .word(t.spaces(end), "+")
        .and_then(|p| t.word(t.spaces(p), "sp"))
        .filter(|&end| !t.is(end, is_word));
    Some((last, i, tail.unwrap_or(end)))
}

/// Серии без «из» — отличие от C# (см. модуль), поэтому только там, где формы
/// C# ничего не нашли. Общее у этих форм — номер, который не бывает годом;
/// одиночный номер — одна серия, а не «с первой по эту».
fn tracker_episodes(t: &Text) -> Option<(i64, i64)> {
    t.find(series_word)
        .or_else(|| t.find(range_of_series))
        .or_else(|| group_release(t))
        .or_else(|| t.find(last_bracket))
        .or_else(|| t.find(last_paren))
}

/// Номер серии без года: `N` = `(?!(?:19[0-9]{2}|20[0-9]{2}|2100)(?![0-9]))[0-9]{1,4}(?![0-9])`.
fn series_number(t: &Text, i: usize) -> Option<(i64, usize)> {
    t.number(i, 1..=4).filter(|&(n, _)| !is_year(n))
}

/// Тире между номерами, с пробелами вокруг: `\s*[-–—]\s*`.
fn dash(t: &Text, i: usize) -> Option<usize> {
    let i = t.spaces(i);
    t.is_any(i, "-–—").then(|| t.spaces(i + 1))
}

/// `(?<first>N)(?:\s*[-–—]\s*(?<last>N))?`, за которым подходит `tail`. Если он
/// не подходит за вторым номером, пробуется один первый: «Серия 5 - 1080p».
fn series(t: &Text, i: usize, tail: impl Fn(usize) -> bool) -> Option<(i64, i64)> {
    let (first, end) = series_number(t, i)?;
    dash(t, end)
        .and_then(|p| series_number(t, p))
        .filter(|&(_, end)| tail(end))
        .map(|(last, _)| (first, last))
        .or_else(|| tail(end).then_some((first, first)))
}

/// anistar: «— Серия 5», «— Серии 1-12»; ещё rudub («Серии 01-04 (HD1080p …)») и
/// nnmclub («серии 1-28 (14-41) из 36»). Не «3 серии 45 мин»: число перед
/// словом — их количество.
/// `(?<!\p{L})(?<![0-9]\s*)сери[яи]\s*:?\s*(?<first>N)(?:\s*[-–—]\s*(?<last>N))?(?![\p{L}0-9])`
fn series_word(t: &Text, i: usize) -> Option<(i64, i64)> {
    let word = t.any_word(i, &["серия", "серии"])?;
    if t.before(i, is_letter) || t.before(t.spaces_before(i), is_digit) {
        return None;
    }
    let mark = t.spaces(word);
    let number = t.spaces(t.word(mark, ":").unwrap_or(mark));
    series(t, number, |end| !t.is(end, is_letter))
}

/// «[1-187 серии]», «(1-8 серии)», «[2 сезон: 1-27 серии]». Одиночное «8 серий»
/// не берётся: это и номер, и количество.
/// `(?<![0-9.\-–—])(?<first>N)\s*[-–—]\s*(?<last>N)\s*сери[яий](?!\p{L})`
fn range_of_series(t: &Text, i: usize) -> Option<(i64, i64)> {
    if t.before(i, |c| is_digit(c) || matches!(c, '.' | '-' | '–' | '—')) {
        return None;
    }
    let (first, end) = series_number(t, i)?;
    let (last, end) = series_number(t, dash(t, end)?)?;
    let end = t.any_word(t.spaces(end), &["серия", "серии", "серий"])?;
    (!t.is(end, is_letter)).then_some((first, last))
}

/// subsplease: «[SubsPlease] Название - 29 (1080p)», «- 01-12 (1080p) [Batch]»,
/// «- 01v2 (1080p)».
/// `(?<=^\s*\[[^\]]*\].*\s)-\s+(?<first>N)(?:-(?<last>N))?(?:v[0-9]{1,2})?\s+\([0-9]{3,4}p\)`
fn group_release(t: &Text) -> Option<(i64, i64)> {
    let name = t.word(t.spaces(0), "[")?;
    let group = t.skip(name, |c| c != ']');
    (group..t.len()).find_map(|i| {
        if !t.before(i, char::is_whitespace) {
            return None;
        }
        let dash = t.word(i, "-")?;
        let number = t.spaces(dash);
        let (first, end) = series_number(t, number).filter(|_| number > dash)?;
        let (last, end) = t
            .word(end, "-")
            .and_then(|p| series_number(t, p))
            .unwrap_or((first, end));
        let version = t.word(end, "v").and_then(|p| t.number(p, 1..=2));
        let end = version.map_or(end, |(_, end)| end);
        let quality = t.word(t.spaces(end), "(").filter(|&p| p > end + 1)?;
        let (_, end) = t.number(quality, 3..=4)?;
        t.word(end, "p)").map(|_| (first, last))
    })
}

/// aniliberty: «[WEB-DL 1080p][AVC][1-12]», «[HEVC][1]» — последняя скобка
/// названия, вплотную к другой.
/// `(?<=\])\[\s*(?<first>N)(?:\s*[-–—]\s*(?<last>N))?\s*\]\s*$`
fn last_bracket(t: &Text, i: usize) -> Option<(i64, i64)> {
    let number = t.word(i, "[").filter(|_| t.before(i, |c| c == ']'))?;
    series(t, t.spaces(number), |end| {
        t.word(t.spaces(end), "]")
            .is_some_and(|end| t.spaces(end) == t.len())
    })
}

/// anifilm и animelayer: «Название (1-10)», «(1—10) [1080p]», «(1)».
/// `\(\s*(?<first>N)(?:\s*[-–—]\s*(?<last>N))?\s*\)\s*(?:\[[0-9]{3,4}p\]\s*)?$`
fn last_paren(t: &Text, i: usize) -> Option<(i64, i64)> {
    let number = t.spaces(t.word(i, "(")?);
    series(t, number, |end| {
        let Some(end) = t.word(t.spaces(end), ")").map(|end| t.spaces(end)) else {
            return false;
        };
        let quality = t
            .word(end, "[")
            .and_then(|p| t.number(p, 3..=4))
            .and_then(|(_, end)| t.word(end, "p]"));
        quality.map_or(end, |end| t.spaces(end)) == t.len()
    })
}

/// Номер части: у следующей части разделённого сезона серии снова с первой
/// («4 сезон. Часть 2: 1-12 серии из 12» — это E17–28).
/// `(?<!\p{L})(?:част\p{L}*|part|cour)\s*(?<part>[0-9]{1,2})(?![0-9-])`
fn later_part(t: &Text, i: usize) -> Option<i64> {
    if t.before(i, is_letter) {
        return None;
    }
    let end = match t.word(i, "част") {
        Some(end) => t.skip(end, is_letter),
        None => t.any_word(i, &["part", "cour"])?,
    };
    let (part, end) = t.number(t.spaces(end), 1..=2)?;
    t.word(end, "-").is_none().then_some(part)
}

/// Серии без сезона — первый сезон, если только сезон не назван словами («Все
/// сезоны») и это не фильм, OVA или спешл.
/// `(?<!\p{L})(?:(?:сезон|season|фильм|спешл|спэшл|special)\p{L}*|ova|oad|ona|ова|movie|sp|(?:тв|tv|tb)-[0-9])(?!\p{L})`
fn no_season_one_guess(t: &Text, i: usize) -> Option<()> {
    if t.before(i, is_letter) {
        return None;
    }
    let stem = ["сезон", "season", "фильм", "спешл", "спэшл", "special"];
    if t.any_word(i, &stem).is_some() {
        return Some(());
    }
    let word = ["ova", "oad", "ona", "ова", "movie", "sp"];
    let end = t.any_word(i, &word).or_else(|| {
        let digit = t.any_word(i, &["тв-", "tv-", "tb-"])?;
        t.is(digit, is_digit).then_some(digit + 1)
    })?;
    (!t.is(end, is_letter)).then_some(())
}

#[cfg(test)]
#[path = "seasonfilter_tests.rs"]
mod tests;
