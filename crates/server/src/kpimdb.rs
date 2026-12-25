//! Названия по идентификатору — IMDb (`tt…`), Кинопоиск (`kp…`), TMDB (`tmdb…`
//! или адрес themoviedb.org) — через внешний сервис Alloha: для
//! `/api/v1.0/torrents` (`server/kpimdb.go` из jacred-go) и для поиска по
//! `imdbid` (`idsearch.rs`).
//!
//! Отличия от Go: API v2, как в C#-jacred (`AllohaTitleResolver`), — в нём есть
//! год и вид; TMDB; идентификатор — без учёта регистра. Неудача и ответ без
//! названия не запоминаются: Go помнит пустой ответ сутки.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;
use ulov_filedb::{IdTitles, TitleKind};

static TMDB_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u:themoviedb\.org/(movie|tv)/([0-9]+))").unwrap());

const API_URL: &str = "https://apbugall.org";
const API_TOKEN: &str = "04941a9a3ca3ac16e2b4327347bbc1";
const TIMEOUT: Duration = Duration::from_secs(8);
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const CACHE_MAX: usize = 5000;
const CACHE_DROP: usize = 500;

/// Идентификатор фильма или сериала.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleId {
    /// `tt0133093`, `kp301` или `tmdb603`.
    key: String,
    /// Вид из адреса themoviedb.org — на случай, если сервис его не назовёт.
    kind: Option<TitleKind>,
}

impl TitleId {
    /// `TryNormalizeId`; не идентификатор — `None`.
    pub fn parse(raw: &str) -> Option<TitleId> {
        let s = raw.trim();
        if let Some(m) = TMDB_URL.captures(s) {
            let tv = m[1].eq_ignore_ascii_case("tv");
            return Some(TitleId {
                key: format!("tmdb{}", &m[2]),
                kind: Some(if tv {
                    TitleKind::Series
                } else {
                    TitleKind::Film
                }),
            });
        }
        let low = s.to_ascii_lowercase();
        let (source, digits) = [
            ("tmdb:", "tmdb"),
            ("tmdb", "tmdb"),
            ("tt", "tt"),
            ("kp", "kp"),
        ]
        .into_iter()
        .find_map(|(prefix, source)| Some((source, low.strip_prefix(prefix)?)))?;
        is_number(digits).then(|| TitleId {
            key: format!("{source}{digits}"),
            kind: None,
        })
    }

    /// Номер IMDb без `tt`.
    pub fn imdb(digits: &str) -> TitleId {
        TitleId {
            key: format!("tt{digits}"),
            kind: None,
        }
    }

    /// Параметр запроса к сервису.
    fn param(&self) -> (&'static str, &str) {
        if let Some(n) = self.key.strip_prefix("tmdb") {
            ("tmdb", n)
        } else if let Some(n) = self.key.strip_prefix("kp") {
            ("kp", n)
        } else {
            ("imdb", &self.key)
        }
    }
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub struct Resolver {
    client: wreq::Client,
    /// Свой адрес сервиса (в тестах) вместо [`API_URL`].
    api_url: OnceLock<String>,
    cache: Mutex<HashMap<String, (IdTitles, Instant)>>,
}

impl Resolver {
    pub fn new() -> Resolver {
        Resolver {
            client: wreq::Client::builder()
                .timeout(TIMEOUT)
                .build()
                .expect("HTTP-клиент для kp/imdb"),
            api_url: OnceLock::new(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_api_url(&self, url: String) {
        let _ = self.api_url.set(url);
    }

    /// `resolveKPImdb` для `/api/v1.0/torrents`: по идентификатору — (поиск,
    /// второе название). Сервис не ответил — пустой поиск, как в Go: без
    /// названия искать нечего. Не идентификатор — `None`.
    pub async fn resolve(&self, raw: &str) -> Option<(String, String)> {
        let id = TitleId::parse(raw)?;
        Some(self.titles(&id).await.map(to_params).unwrap_or_default())
    }

    /// Названия, год и вид. Сервис не ответил или не знает идентификатора — `None`.
    pub async fn titles(&self, id: &TitleId) -> Option<IdTitles> {
        let mut titles = match self.cached(&id.key) {
            Some(t) => t,
            None => match self.fetch(id).await {
                Ok((t, mut keys)) => {
                    // Тот же фильм спросят и по другому идентификатору.
                    keys.push(id.key.clone());
                    self.store(keys, &t);
                    t
                }
                Err(e) => {
                    tracing::warn!("kp/imdb {}: {e}", id.key);
                    return None;
                }
            },
        };
        titles.kind = titles.kind.or(id.kind);
        // Клиент сравнит номер со своим, и у сервиса он бывает другим.
        if id.key.starts_with("tt") {
            titles.imdb = id.key.clone();
        }
        Some(titles)
    }

    fn cached(&self, key: &str) -> Option<IdTitles> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let (titles, created) = cache.get(key)?;
        if created.elapsed() > CACHE_TTL {
            cache.remove(key);
            return None;
        }
        Some(titles.clone())
    }

    fn store(&self, keys: Vec<String>, titles: &IdTitles) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= CACHE_MAX {
            let before = cache.len();
            cache.retain(|_, (_, created)| created.elapsed() <= CACHE_TTL);
            if cache.len() == before {
                let drop: Vec<String> = cache.keys().take(CACHE_DROP).cloned().collect();
                for k in drop {
                    cache.remove(&k);
                }
            }
        }
        for key in keys {
            cache.insert(key, (titles.clone(), Instant::now()));
        }
    }

    /// Ответ сервиса и ключи кэша по всем идентификаторам из него.
    async fn fetch(&self, id: &TitleId) -> Result<(IdTitles, Vec<String>), String> {
        let base = self.api_url.get().map_or(API_URL, String::as_str);
        let (name, value) = id.param();
        let resp = self
            .client
            .get(format!("{base}/v2/movies/search?{name}={value}"))
            .header("Authorization", format!("Bearer {API_TOKEN}"))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let body = resp.bytes().await.map_err(|e| e.to_string())?;
        let body: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        let data = &body["data"];
        let text = |v: &Value| v.as_str().unwrap_or("").trim().to_string();
        let ids = &data["ids"];
        let imdb = text(&ids["imdb"]).to_ascii_lowercase();
        let imdb = imdb.strip_prefix("tt").unwrap_or(&imdb);
        let titles = IdTitles {
            name: text(&data["name"]),
            original_name: text(&data["original_name"]),
            alternative_name: text(&data["alternative_name"]),
            year: number(&data["year"]).parse().unwrap_or(0),
            kind: kind_of(&text(&data["category"]["slug"])),
            imdb: if is_number(imdb) {
                format!("tt{imdb}")
            } else {
                String::new()
            },
            any_type: false,
        };
        if titles.name.is_empty() && titles.original_name.is_empty() {
            return Err("no title in the answer".into());
        }
        let keys = [
            ("tt", imdb.to_string()),
            ("kp", number(&ids["kp"])),
            ("tmdb", number(&ids["tmdb"])),
        ]
        .into_iter()
        .filter(|(_, n)| is_number(n))
        .map(|(source, n)| format!("{source}{n}"))
        .collect();
        Ok((titles, keys))
    }
}

/// Число из ответа: само или строкой.
fn number(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => String::new(),
    }
}

/// `MapCategorySlug` и `IsSeries`: «anime» у сервиса — фильм, «anime-serial» —
/// сериал.
fn kind_of(slug: &str) -> Option<TitleKind> {
    match slug.to_ascii_lowercase().as_str() {
        "movie" | "anime" => Some(TitleKind::Film),
        "serial" | "tv-show" | "anime-serial" => Some(TitleKind::Series),
        _ => None,
    }
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

/// `resolutionToParams`: ищем по оригинальному названию, русское — второе.
fn to_params(t: IdTitles) -> (String, String) {
    if t.original_name.is_empty() {
        (t.name, String::new())
    } else {
        (t.original_name, t.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> Option<(String, Option<TitleKind>)> {
        TitleId::parse(raw).map(|id| (id.key, id.kind))
    }

    #[test]
    fn title_ids() {
        for (raw, key) in [
            ("tt0137523", "tt0137523"),
            (" TT0137523\n", "tt0137523"),
            ("kp301", "kp301"),
            ("KP464963", "kp464963"),
            ("tmdb1315772", "tmdb1315772"),
            ("tmdb:1315772", "tmdb1315772"),
            ("TMDB550", "tmdb550"),
        ] {
            assert_eq!(parsed(raw), Some((key.into(), None)), "{raw}");
        }
        for (raw, key, kind) in [
            (
                "https://www.themoviedb.org/movie/1315772-minions-monsters?language=en-US",
                "tmdb1315772",
                TitleKind::Film,
            ),
            (
                "https://www.themoviedb.org/tv/1399-game-of-thrones",
                "tmdb1399",
                TitleKind::Series,
            ),
            ("http://TheMovieDB.org/TV/550", "tmdb550", TitleKind::Series),
        ] {
            assert_eq!(parsed(raw), Some((key.into(), Some(kind))), "{raw}");
        }
        for raw in [
            "",
            "   ",
            "Fight Club",
            "1315772",
            "tt",
            "tt12x",
            "tmdb::5",
            "kp:301",
            "tt٠١٢٣٤٥٦",
            "imdb0137523",
            "https://www.imdb.com/title/tt0137523/",
            "https://www.themoviedb.org/person/6384",
        ] {
            assert_eq!(parsed(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn kinds_from_the_category() {
        for (slug, kind) in [
            ("movie", Some(TitleKind::Film)),
            ("anime", Some(TitleKind::Film)),
            ("serial", Some(TitleKind::Series)),
            ("tv-show", Some(TitleKind::Series)),
            ("Anime-Serial", Some(TitleKind::Series)),
            ("", None),
            ("concert", None),
        ] {
            assert_eq!(kind_of(slug), kind, "{slug}");
        }
    }

    #[test]
    fn torrents_search_by_the_original_name() {
        let params = |name: &str, original: &str| {
            to_params(IdTitles {
                name: name.into(),
                original_name: original.into(),
                ..IdTitles::default()
            })
        };
        assert_eq!(
            params("Матрица", "The Matrix"),
            ("The Matrix".into(), "Матрица".into())
        );
        assert_eq!(params("", "Dune"), ("Dune".into(), String::new()));
        assert_eq!(params("Брат", ""), ("Брат".into(), String::new()));
    }

    /// Токен не попадает в текст ошибки, а с ним и в лог.
    #[tokio::test]
    async fn errors_do_not_show_the_token() {
        let r = Resolver::new();
        r.set_api_url("http://127.0.0.1:1".into());
        let e = r.fetch(&TitleId::imdb("0133093")).await.unwrap_err();
        assert!(!e.contains(API_TOKEN), "{e}");
    }

    #[test]
    fn the_cache_stays_bounded() {
        let r = Resolver::new();
        for i in 0..CACHE_MAX + 10 {
            r.store(vec![format!("tt{i}")], &IdTitles::default());
        }
        assert!(r.cache.lock().unwrap().len() <= CACHE_MAX);
        assert!(r.cached(&format!("tt{}", CACHE_MAX + 9)).is_some());
    }

    #[test]
    fn titles_are_forgotten_after_a_day() {
        let r = Resolver::new();
        let put = |age: Duration| {
            let created = Instant::now().checked_sub(age).unwrap();
            let mut cache = r.cache.lock().unwrap();
            cache.insert("tt1".into(), (IdTitles::default(), created));
        };
        put(CACHE_TTL - Duration::from_secs(60));
        assert!(r.cached("tt1").is_some());
        put(CACHE_TTL + Duration::from_secs(1));
        assert!(r.cached("tt1").is_none());
    }
}
