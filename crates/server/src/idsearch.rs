//! Поиск по идентификатору в Torznab, Jackett JSON и Prowlarr. Radarr и Sonarr
//! спрашивают `t=movie&imdbid=0133093` или `t=tvsearch&imdbid=…&season=…` без
//! `q`, если caps объявляет `imdbid`. У Go такой запрос пуст; здесь — как в
//! C#-jacred (`IndexerRequestParams`, ветка `imdbMode` в `IndexerSearchEngine`):
//! идентификатор переводится в названия (`kpimdb.rs`), а раздачи ищет
//! `jackett_search` по `SearchParams::by_id`, поэтому всё после него — как у
//! обычного поиска.
//!
//! Перевод асинхронный и идёт до обработчика (`Server::search_route`): ответ
//! сервиса ждёт задача, а не поток пула блокирующих.
//!
//! Отличие от C#: режим работает и с категориями. Там `cat` включает `CardMode`,
//! а он выключает `imdbMode`, и ищется текст «tt…». Radarr шлёт `cat` всегда, так
//! что по `imdbid`, который объявляет caps, он не находит ничего.

use ulov_filedb::IdTitles;
use ulov_filedb::gostr::to_lower;
use ulov_filedb::gourl::Values;

use crate::kpimdb::TitleId;
use crate::{Request, Server, first_query};

/// Идентификатор в запросе и то, что о нём узнали.
#[derive(Default)]
pub enum IdQuery {
    /// Идентификатора нет: обычный поиск.
    #[default]
    No,
    /// Сервис не ответил или не знает такого. Выдача пуста, и в кэш ответов она
    /// не кладётся: сбой на минуту не должен держаться пять.
    Unknown,
    Found(IdTitles),
}

impl IdQuery {
    /// Искать нечего: идентификатор неизвестен, либо нет ни его, ни текста.
    pub fn nothing_to_search(&self, texts: [&str; 3]) -> bool {
        match self {
            IdQuery::No => texts.iter().all(|t| t.trim().is_empty()),
            IdQuery::Unknown => true,
            IdQuery::Found(_) => false,
        }
    }

    pub fn titles(&self) -> Option<IdTitles> {
        match self {
            IdQuery::Found(t) => Some(t.clone()),
            _ => None,
        }
    }
}

pub async fn resolve(s: &Server, req: &Request) -> IdQuery {
    let q = req.query();
    let Some(id) = requested_id(&q) else {
        return IdQuery::No;
    };
    match s.kp.titles(&id).await {
        Some(mut titles) => {
            titles.any_type = has_categories(&q);
            IdQuery::Found(titles)
        }
        None => IdQuery::Unknown,
    }
}

/// Идентификатор из текста запроса, а без текста — из `imdbid`. Обычный текст
/// главнее `imdbid`, названия (`title`, `title_original`) главнее всего. Текст
/// из одного номера серии — не название: Sonarr ищет так аниме.
fn requested_id(q: &Values) -> Option<TitleId> {
    if !first_query(q, &["title", "title_original"]).is_empty() {
        return None;
    }
    let mut texts = ["q", "query", "Query"]
        .map(|k| q.get(k))
        .into_iter()
        .filter(|v| !unquote(v).is_empty())
        .peekable();
    let by_episode = matches!(to_lower(q.get("t").trim()).as_str(), "tv" | "tvsearch")
        && texts.clone().all(|v| episode_number(&v).is_some());
    if texts.peek().is_none() || by_episode {
        return client_id(&first_query(q, &["imdbid", "imdb_id", "imdbId"]));
    }
    // Какой из параметров главный, решает обработчик, и порядок у них разный:
    // текст хотя бы в одном — это поиск по тексту.
    texts
        .map(|v| client_id(&v))
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .next()
}

/// Сквозной номер серии вместо текста: `t=tvsearch&imdbid=tt30217403&q=05`.
pub fn episode_number(text: &str) -> Option<i64> {
    let s = unquote(text);
    ((1..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| crate::atoi(s))
        .filter(|n| *n > 0)
}

/// `NormalizeImdbId`: идентификатор, как его пишут клиенты, — в кавычках или
/// номером IMDb без `tt` (так шлёт Radarr).
fn client_id(raw: &str) -> Option<TitleId> {
    let s = unquote(raw);
    if (7..=10).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) {
        return Some(TitleId::imdb(s));
    }
    TitleId::parse(s)
}

/// `StripWrappingQuotes`.
fn unquote(v: &str) -> &str {
    let s = v.trim();
    ['"', '\'']
        .iter()
        .find_map(|q| s.strip_prefix(*q)?.strip_suffix(*q))
        .map_or(s, str::trim)
}

/// Прислал ли клиент категории (`CategoriesFromQuery`): `cat`, `category`,
/// `categories` и `Category[…]` хотя бы с одним положительным числом.
fn has_categories(q: &Values) -> bool {
    q.keys().into_iter().any(|key| {
        let key = String::from_utf8_lossy(key);
        let name = to_lower(&key);
        (matches!(name.as_str(), "cat" | "category" | "categories")
            || name.starts_with("category["))
            && q.all(&key).iter().any(|v| {
                String::from_utf8_lossy(v)
                    .split(',')
                    .any(|n| n.trim().parse::<i64>().is_ok_and(|n| n > 0))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ulov_filedb::gourl::parse_query;

    fn id(query: &str) -> Option<TitleId> {
        requested_id(&parse_query(query))
    }

    #[test]
    fn where_the_id_comes_from() {
        let matrix = TitleId::parse("tt0133093");
        for query in [
            "imdbid=0133093",
            "imdbid=tt0133093",
            "imdbid=%22tt0133093%22",
            "imdbid=%27+0133093+%27",
            "imdb_id=TT0133093",
            "imdbId=0133093",
            "imdbid=+&imdb_id=0133093",
            "q=tt0133093",
            "query=0133093",
            "Query=%22tt0133093%22",
            "q=tt0133093&imdbid=0000001",
            "q=&query=+&imdbid=0133093",
            "q=%22%22&imdbid=0133093",
            "q=tt0133093&query=0133093",
            "title=+&title_original=&imdbid=0133093",
        ] {
            assert_eq!(id(query), matrix, "{query}");
        }
        assert_eq!(id("q=kp301"), TitleId::parse("kp301"));
        assert_eq!(id("q=tmdb:603"), TitleId::parse("tmdb603"));
        for query in [
            "",
            "t=movie",
            "imdbid=",
            "imdbid=133093",
            "imdbid=12345678901",
            "imdbid=Matrix",
            "imdbid=%22",
            "tvdbid=0081189",
            "tmdbid=0000603",
            "q=Matrix",
            "q=Matrix&imdbid=0133093",
            "q=1917&imdbid=0133093",
            // Обработчику Jackett главнее `query`, Torznab — `q`.
            "q=tt0133093&query=Matrix",
            "q=Matrix&query=tt0133093",
            "title=Matrix&imdbid=0133093",
            "title_original=Matrix&q=tt0133093",
        ] {
            assert_eq!(id(query), None, "{query}");
        }
        assert!(id("imdbid=1234567890").is_some());
    }

    #[test]
    fn categories_of_any_spelling() {
        for query in [
            "cat=2000,2010",
            "cat=,5000",
            "categories=2000&categories=2010",
            "Category[]=2000",
            "category%5B0%5D=+5070",
            "CATEGORY=2000",
        ] {
            assert!(has_categories(&parse_query(query)), "{query}");
        }
        for query in [
            "",
            "cat=",
            "cat=0",
            "cat=-1",
            "cat=movies",
            "cats=2000",
            "categoryid=2000",
        ] {
            assert!(!has_categories(&parse_query(query)), "{query}");
        }
    }
}
