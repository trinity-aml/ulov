//! Поиск по идентификатору фильма или сериала (`imdbid=` от Radarr и Sonarr,
//! `tt…`, `kp…`, `tmdb…`): названия уже известны от внешнего сервиса, и имя
//! раздачи должно совпасть с одним из них целиком. У Go такого поиска нет;
//! правила — из C#-jacred (`IndexerSearchEngine.V1SearchAsync`,
//! `FastDbIndex.FranchiseKeys`).

use super::*;

/// Самое короткое название (в знаках `search_name`), которое ищется за
/// приставкой: «Исчезновение Элеанор Ригби: Она» — не «Она» того же года.
const MIN_FRANCHISE_TITLE: usize = 5;

/// Сколько бакетов может дать одно название: названием фильма о Бонде
/// кончаются самое большее девять, а словом «огонь» — сотни чужих.
const MAX_FRANCHISE_KEYS: usize = 50;

const FILM_TYPES: &[&str] = &["movie", "multfilm", "documovie", "anime"];
const SERIES_TYPES: &[&str] = &["serial", "multserial", "docuserial", "tvshow", "anime"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleKind {
    Film,
    Series,
}

/// Что известно о фильме или сериале по его идентификатору. Пустая строка и
/// год 0 — неизвестно.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdTitles {
    pub name: String,
    pub original_name: String,
    pub alternative_name: String,
    pub year: i64,
    pub kind: Option<TitleKind>,
    /// Номер IMDb (`tt0133093`): по нему клиент узнаёт свой фильм в ответе.
    pub imdb: String,
    /// Не сверять тип раздачи с `kind`: клиент сам прислал категории.
    pub any_type: bool,
}

impl Db {
    /// Раздачи фильма или сериала `titles`. Год из запроса главнее года сервиса.
    pub(super) fn search_by_id(&self, p: &SearchParams, titles: &IdTitles) -> Collected {
        let name = search_name(&titles.name);
        let original = search_name(&titles.original_name);
        let alternative = search_name(&titles.alternative_name);
        let names = [name.as_str(), &original, &alternative];
        // Пары русскому названию за приставкой. Пустое второе в пары не годится:
        // без оригинала хватило бы одной русской стороны.
        let originals: &[&str] = if alternative.is_empty() {
            &[&original]
        } else {
            &[&original, &alternative]
        };
        let series = titles.kind == Some(TitleKind::Series);
        let year = if p.year > 0 { p.year } else { titles.year };

        let exact = self.matching_shard_keys(&names, false, 0);
        let mut keys: Vec<Key> = exact.iter().cloned().collect();
        keys.sort_unstable();
        // За приставкой ищутся только фильмы того же года (ниже), и лимит
        // чтения сначала достаётся точным совпадениям.
        if !series && titles.year > 0 {
            let prefixed = self.franchise_keys(&name, originals);
            keys.extend(prefixed.into_iter().filter(|key| !exact.contains(key)));
        }
        if self.limit_reads() {
            keys.truncate(self.max_read_file());
        }

        let mut found = Collected::default();
        for t in keys.iter().flat_map(|key| self.records(key)) {
            let types = types_of(&t);
            let released = as_int(t.get("relased"));
            if jackett_skip(&t)
                || !year_fits(released, year, series)
                || !(titles.any_type || kind_fits(&types, titles.kind))
                || another_series(&t, released, titles.year)
            {
                continue;
            }
            let (n, o) = search_names(&t);
            let same = names
                .iter()
                .any(|want| !want.is_empty() && (n == *want || o == *want));
            // Приставка — слабый признак: год точный («Механик: Воскрешение»
            // 2016 года — не «Воскрешение» 2015-го), а раздача — фильм, даже
            // если типы не сверяются.
            let prefixed = || {
                released == titles.year
                    && has_any(&types, FILM_TYPES)
                    && originals.iter().any(|original| {
                        is_franchise_match(
                            &as_string(t.get("name")),
                            &as_string(t.get("originalname")),
                            &name,
                            original,
                        )
                    })
            };
            if same || prefixed() {
                found.add(self, t);
            }
        }
        found
    }

    /// Ключи бакетов, где перед названием стоит приставка («Джеймс Бонд 007:
    /// Голдфингер»): половина ключа — русская для `name`, оригинальная для
    /// `originals` — длиннее названия и кончается им. Двоеточия в ключе нет,
    /// поэтому записи проверяет ещё [`is_franchise_match`].
    ///
    /// Обход всех ключей, а не отдельный индекс по концу названия, как в C#: на
    /// 200 тысячах ключей — около 20 мс, вдвое быстрее обычного поиска по тексту.
    fn franchise_keys(&self, name: &str, originals: &[&str]) -> BTreeSet<Key> {
        let long = |title: &str| title.chars().count() >= MIN_FRANCHISE_TITLE;
        // Половина ключа (0 — русская) и чем она должна кончаться.
        let sides: Vec<(usize, &str)> = std::iter::once((0, name))
            .chain(originals.iter().map(|o| (1, *o)))
            .filter(|(_, title)| long(title))
            .collect();
        let behind = |halves: [&str; 2], (half, title): (usize, &str)| {
            halves[half].len() > title.len() && halves[half].ends_with(title)
        };
        let keys = self.master_keys_where(|key| {
            let halves = halves(key);
            sides.iter().any(|side| behind(halves, *side))
        });
        let mut out = BTreeSet::new();
        for side in sides {
            let found = keys.iter().filter(|key| behind(halves(key), side));
            if found.clone().count() <= MAX_FRANCHISE_KEYS {
                out.extend(found.cloned());
            }
        }
        out
    }
}

/// Первый сезон намного позже начала сериала — другой сериал с тем же именем:
/// «Клиника» 2026 года — не «Клиника» 2001-го.
fn another_series(t: &Torrent, released: i64, year: i64) -> bool {
    year > 0 && released > year + 1 && seasonfilter::only_first_season(t)
}

/// Русская и оригинальная половины ключа бакета.
fn halves(key: &str) -> [&str; 2] {
    key.split_once(':').map_or([key, ""], |(n, o)| [n, o])
}

/// Год раздачи подходит (`MatchesCardYear`): неизвестный — всегда, фильм — ±1,
/// сериал — не раньше `year - 1`: поздние сезоны записаны годом своего выхода.
fn year_fits(released: i64, year: i64, series: bool) -> bool {
    if year <= 0 || released <= 0 {
        true
    } else if series {
        released >= year - 1
    } else {
        year_near(released, year)
    }
}

/// Раздача того же вида. C# сверяет одно имя типа (`FilterByType`: «movie»,
/// «serial» или «anime») и теряет мультфильмы, документальное кино и фильмы
/// аниме в других разделах, хотя рядом сам считает фильмом все четыре типа
/// (`IsFilm`). Здесь тип отличает только фильм от сериала.
fn kind_fits(types: &[String], kind: Option<TitleKind>) -> bool {
    match kind {
        Some(TitleKind::Film) => has_any(types, FILM_TYPES),
        Some(TitleKind::Series) => has_any(types, SERIES_TYPES),
        None => true,
    }
}

/// Название записи — искомое, но с приставкой до двоеточия (`IsFranchiseMatch`).
/// `sn` и `so` — русское и оригинальное название в виде `search_name`. Известны
/// оба — должны подойти обе стороны: «Мертвые как я: Жизнь после смерти / Dead
/// Like Me: Life After Death» — не «Жизнь после смерти / After.Life».
fn is_franchise_match(name: &str, original: &str, sn: &str, so: &str) -> bool {
    let long = |title: &str| title.chars().count() >= MIN_FRANCHISE_TITLE;
    match (sn.is_empty(), so.is_empty()) {
        (false, false) => {
            (long(sn) || long(so)) && side_matches(name, sn) && side_matches(original, so)
        }
        (false, true) => long(sn) && behind_prefix(name, sn, false),
        (true, false) => long(so) && behind_prefix(original, so, false),
        (true, true) => false,
    }
}

fn side_matches(title: &str, want: &str) -> bool {
    search_name(title) == want || behind_prefix(title, want, true)
}

/// После какого-нибудь двоеточия в `title` стоит `want`, а перед ним — не
/// пусто. С `tail` хватает и конца `want`: у сервиса бывает своя приставка
/// («James Bond 04.5 - Never Say Never Again»).
fn behind_prefix(title: &str, want: &str, tail: bool) -> bool {
    title.match_indices(':').any(|(i, _)| {
        let rest = search_name(&title[i + 1..]);
        !search_name(&title[..i]).is_empty()
            && (rest == want
                || (tail && rest.chars().count() >= MIN_FRANCHISE_TITLE && want.ends_with(&rest)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bucket, name_to_hash};
    use ulov_config::Config;

    /// Таблица C#-теста `IsFranchiseMatch_LooksBehindAColon` и свои случаи в конце.
    #[test]
    fn titles_behind_a_prefix() {
        let bond = "Джеймс Бонд 007: Голдфингер";
        let bond_en = "James Bond 007: Goldfinger";
        let gold = ("голдфингер", "goldfinger");
        let reaper = "Мертвые как я: Жизнь после смерти";
        let reaper_en = "Dead Like Me: Life After Death";
        for (name, original, (sn, so), want) in [
            (bond, bond_en, gold, true),
            ("Голдфингер", bond_en, gold, true),
            (
                "Джеймс Бонд: Доктор Ноу",
                "James Bond: Dr. No",
                ("докторноу", "drno"),
                true,
            ),
            (
                "Звёздные войны: Эпизод 5: Империя наносит ответный удар",
                "",
                ("империянаноситответныйудар", ""),
                true,
            ),
            (
                "Джеймс Бонд 007. Голдфингер",
                "James Bond 007. Goldfinger",
                gold,
                false,
            ),
            (
                "Джеймс Бонд 007: Шаровая молния",
                "James Bond 007: Thunderball",
                gold,
                false,
            ),
            (": Голдфингер", "", ("голдфингер", ""), false),
            ("Голдфингер", "", ("голдфингер", ""), false),
            (
                "Исчезновение Элеанор Ригби: Она",
                "The Disappearance of Eleanor Rigby: Her",
                ("она", "her"),
                false,
            ),
            (
                "Джеймс Бонд 007: Никогда не говори никогда",
                "James Bond 007: Never Say Never Again",
                ("никогданеговориникогда", "jamesbond045neversayneveragain"),
                true,
            ),
            (reaper, reaper_en, ("жизньпослесмерти", "afterlife"), false),
            (reaper, reaper_en, ("жизньпослесмерти", ""), true),
            // Известно только оригинальное название.
            (bond, bond_en, ("", "goldfinger"), true),
            (bond, "Goldfinger", ("", "goldfinger"), false),
            ("Она: Он", "She: Him", ("", "him"), false),
            ("Она: Он", "", ("он", ""), false),
            // Длинным хватает быть одному из двух.
            ("Бонд: Ноу", "Bond: Goldfinger", ("ноу", "goldfinger"), true),
            // Одной стороны мало, даже если вторая — с приставкой.
            (bond, "Thunderball", gold, false),
            // Без русского имени у записи русская сторона не подходит.
            ("", bond_en, gold, false),
            // Хвост искомого названия короче пяти знаков — не доказательство.
            ("Агент: Ноу", "Agent: Dr. No", ("докторноу", "drno"), false),
            // Хвостом бывает и искомое, но только когда известны обе стороны.
            (bond, "", ("агентголдфингер", ""), false),
            (bond, bond_en, ("", "agentgoldfinger"), false),
            (bond, bond_en, ("", ""), false),
        ] {
            assert_eq!(
                is_franchise_match(name, original, sn, so),
                want,
                "{name} / {original}: {sn}, {so}"
            );
        }
    }

    /// Таблица C#-теста `MatchesCardYear_UnknownRelasedPasses`.
    #[test]
    fn years_of_films_and_series() {
        for (released, year, film, series) in [
            (0, 2026, true, true),
            (2026, 0, true, true),
            (2026, 2026, true, true),
            (2025, 2026, true, true),
            (2027, 2026, true, true),
            (2024, 2026, false, false),
            (2028, 2026, false, true),
        ] {
            assert_eq!(year_fits(released, year, false), film, "{released}, {year}");
            assert_eq!(
                year_fits(released, year, true),
                series,
                "{released}, {year}"
            );
        }
    }

    fn put(db: &Db, name: &str, original: &str, year: i64) {
        let url = format!("http://t.test/{name}/{original}/{year}");
        let hash = crate::md5_hex(&url);
        let Value::Object(t) = serde_json::json!({
            "trackerName": "kinozal", "url": url, "title": url,
            "name": name, "originalname": original, "relased": year,
            "types": ["movie"], "magnet": format!("magnet:?xt=urn:btih:{hash}00000000"),
            "createTime": "2024-01-01T00:00:00Z", "updateTime": "2024-01-01T00:00:00Z",
        }) else {
            unreachable!()
        };
        let bucket: Bucket = [(url, Some(t.into()))].into_iter().collect();
        db.save_bucket(&name_to_hash(name, original), bucket, GoTime::now());
    }

    fn db(dir: &std::path::Path, max_read_file: i64) -> Db {
        let mut cfg = Config::defaults();
        cfg.max_read_file = max_read_file;
        Db::new(cfg, dir)
    }

    fn names(db: &Db, name: &str, original: &str, alternative: &str, year: i64) -> Vec<String> {
        let p = SearchParams {
            by_id: Some(IdTitles {
                name: name.into(),
                original_name: original.into(),
                alternative_name: alternative.into(),
                year,
                ..IdTitles::default()
            }),
            ..SearchParams::default()
        };
        let mut out: Vec<String> = db
            .jackett_search(&p)
            .results
            .iter()
            .map(|t| as_string(t.get("name")).into_owned())
            .collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn franchise_keys_stay_on_their_side() {
        let tmp = tempfile::tempdir().unwrap();
        let db = db(tmp.path(), 200);
        put(&db, "Бонд: Голдфингер", "Bond: Goldfinger", 1964);
        put(&db, "Голдфингер", "Goldfinger", 1964);
        put(&db, "Бонд: Голдфингер", "Other", 1964);
        // Русское название на оригинальной стороне ключа — не та сторона.
        put(&db, "Прочее", "Бонд: Голдфингер", 1964);
        // Название в начале половины — не за приставкой.
        put(&db, "Голдфингер навсегда", "Goldfinger Forever", 1964);
        let both = "бондголдфингер:bondgoldfinger";
        let russian = "бондголдфингер:other";
        let keys = |name: &str, originals: &[&str]| {
            db.franchise_keys(name, originals)
                .iter()
                .map(Key::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(keys("голдфингер", &["goldfinger", ""]), [both, russian]);
        assert_eq!(keys("голдфингер", &["", ""]), [both, russian]);
        assert_eq!(keys("", &["goldfinger", ""]), [both]);
        assert_eq!(keys("", &["нет", "goldfinger"]), [both]);
        // Четыре знака — уже коротко, пять — ещё нет.
        assert_eq!(keys("нгер", &["nger"]), [""; 0]);
        let plain = "голдфингер:goldfinger";
        assert_eq!(keys("ингер", &[]), [both, russian, plain]);
        assert_eq!(keys("", &["inger"]), [both, plain]);
    }

    #[test]
    fn too_common_a_title_gets_no_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let db = db(tmp.path(), 200);
        put(&db, "Огонь и лёд", "Fire and Ice", 2001);
        for i in 0..50 {
            put(
                &db,
                &format!("Серия {i}: Огонь и лёд"),
                &format!("Series {i}: Fire and Ice"),
                2001,
            );
        }
        let find = || names(&db, "Огонь и лёд", "Fire and Ice", "", 2001);
        assert_eq!(find().len(), 51);
        put(
            &db,
            "Серия 50: Огонь и лёд",
            "Series 50: Fire and Ice",
            2001,
        );
        assert_eq!(find(), ["Огонь и лёд"]);
        // Предел — на каждую сторону отдельно.
        put(&db, "Сага: Огонь и лёд", "Saga: Ice", 2001);
        assert_eq!(
            names(&db, "Огонь и лёд", "Saga: Ice", "", 2001),
            ["Огонь и лёд", "Сага: Огонь и лёд"]
        );
    }

    /// Точные совпадения читаются первыми, хотя по алфавиту они позже.
    #[test]
    fn the_read_limit_goes_to_exact_titles_first() {
        let tmp = tempfile::tempdir().unwrap();
        for (limit, want) in [
            (0, &[][..]),
            (1, &["Голдфингер"][..]),
            (2, &["Бонд: Голдфингер", "Голдфингер"][..]),
        ] {
            let db = db(&tmp.path().join(limit.to_string()), limit);
            put(&db, "Бонд: Голдфингер", "Bond: Goldfinger", 1964);
            put(&db, "Голдфингер", "Goldfinger", 1964);
            assert_eq!(names(&db, "Голдфингер", "Goldfinger", "", 1964), want);
        }
        // Бакет, который подходит и целиком, и с приставкой, — один раз.
        let half = db(&tmp.path().join("half"), 2);
        put(&half, "Бонд: Голдфингер", "Goldfinger", 1964);
        put(
            &half,
            "Джеймс Бонд: Голдфингер",
            "James Bond: Goldfinger",
            1964,
        );
        assert_eq!(
            names(&half, "Голдфингер", "Goldfinger", "", 1964),
            ["Бонд: Голдфингер", "Джеймс Бонд: Голдфингер"]
        );
        // Из точных лимит берёт первые по алфавиту.
        let many = db(&tmp.path().join("many"), 1);
        for i in 0..20 {
            put(&many, "Голдфингер", &format!("Part {i:02}"), 1964);
        }
        let p = SearchParams {
            by_id: Some(IdTitles {
                name: "Голдфингер".into(),
                ..IdTitles::default()
            }),
            ..SearchParams::default()
        };
        let first = many.jackett_search(&p).results;
        assert_eq!(first.len(), 1);
        assert_eq!(as_string(first[0].get("originalname")), "Part 00");
    }

    /// Без вида год — как у фильма, без года приставка не ищется, а пустые
    /// названия не подходят ни к чему.
    #[test]
    fn little_is_known_about_the_title() {
        let tmp = tempfile::tempdir().unwrap();
        let db = db(tmp.path(), 200);
        put(&db, "Голдфингер", "Goldfinger", 1964);
        put(&db, "Голдфингер", "Goldfinger 2", 1970);
        put(&db, "Бонд: Голдфингер", "Bond: Goldfinger", 1964);
        put(&db, "Бонд: Голдфингер", "Bond: Goldfinger 0", 0);
        put(&db, "!!!", "", 1964);
        put(&db, "Бонд. Голдфингер", "", 1964);
        let both = ["Бонд: Голдфингер", "Голдфингер"];
        assert_eq!(names(&db, "Голдфингер", "", "", 1964), both);
        assert_eq!(names(&db, "", "Goldfinger", "", 1964), both);
        assert_eq!(names(&db, "", "", "Goldfinger", 1964), both);
        assert_eq!(names(&db, "Голдфингер", "", "", 0), ["Голдфингер"; 2]);
        assert_eq!(names(&db, "金手指", "", "", 1964), [""; 0]);
    }
}
