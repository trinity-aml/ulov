//! Torznab XML для Sonarr, Radarr и Prowlarr — `server/torznab.go` из
//! jacred-go. Разметка повторяет Go до байта: клиенты уже настроены на неё.
//! Отличия от Go:
//! - в атрибутах `language` — английские названия языков (`languages`);
//! - caps объявляют поиск по `imdbid` (`idsearch.rs`);
//! - `season` и `episode` читаются и из названия (`seasonfilter`), и по тем же
//!   правилам `season` и `ep` запроса отбирают выдачу. Go на них не смотрит;
//! - номер серии аниме в тексте (`q=05` рядом с `imdbid`, «Dan Da Dan 05») —
//!   фильтр, а не название (`split_episode`);
//! - когда ищут сериалы, название начинается с пометки, которую читает Sonarr
//!   (`sonarr_title`), а строки поиска по идентификатору несут номер IMDb;
//! - запрос без текста и идентификатора — лента новых раздач (`latest`). У Go она
//!   пуста, а Radarr, Sonarr и Prowlarr индексатор с пустой лентой не добавляют.
//!
//! Ссылка в `<link>` и `<enclosure>` — magnet: файлов `.torrent` у сервера нет,
//! а в тех, что отдают трекеры, зашит passkey аккаунта.

use std::sync::LazyLock;

use regex::Regex;
use ulov_filedb::gostr::{equal_fold, to_lower};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::gourl::Values;
use ulov_filedb::seasonfilter::{self, SeriesMark};
use ulov_filedb::{SearchParams, Torrent, md5_hex};

use crate::api::{
    filter_by_season, filter_by_tracker, from_tracker, is_aggregate_indexer, search_params,
    search_with_fallbacks,
};
use crate::fields::{
    categories, enrich_with_tracks, filedb_time, normalize_detail_url, parse_size, s_int, s_str,
    strings_from,
};
use crate::idsearch::{self, IdQuery};
use crate::{
    Request, Response, Server, absolute_url, atoi, cache, first_query, parse_optional_int,
    torznablang, xml_escape,
};

static TORZNAB_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^/api/v2\.0/indexers/([^/]+)/results/torznab/api/?$").unwrap()
});
static NEWZNAB_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^/api/v1/indexer/([^/]+)/newznab/?$").unwrap());
static INFO_HASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)btih:([a-f0-9]{32,40})").unwrap());
static CYRILLIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Cyrillic}").unwrap());

const XML_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";
const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 1000;
/// Как глубоко можно пролистать ленту: Radarr и Sonarr берут не больше 30 страниц.
const FEED_DEPTH: i64 = 3000;
/// Параметры, с которыми запрос без текста — всё равно поиск, а не лента.
const SEARCH_KEYS: [&str; 16] = [
    "imdbid", "imdb_id", "tvdbid", "tmdbid", "rid", "tvmazeid", "traktid", "doubanid", "season",
    "ep", "episode", "year", "genre", "artist", "album", "author",
];

/// Имена трекеров для `t=indexers` — маршруты `/cron/<имя>` в jacred-go.
const TRACKER_NAMES: [&str; 25] = [
    "anibelka",
    "anidub",
    "anifilm",
    "aniliberty",
    "animelayer",
    "anistar",
    "bitru",
    "bitruapi",
    "kinozal",
    "knaben",
    "korsars",
    "leproduction",
    "lostfilm",
    "mazepa",
    "megapeer",
    "nnmclub",
    "rudub",
    "rutor",
    "rutracker",
    "selezen",
    "subsplease",
    "toloka",
    "torrentby",
    "ultradox",
    "viruseproject",
];

/// `torznabIndexerFromPath`: сегмент трекера из пути; "" — все трекеры.
pub fn indexer_from_path(path: &str) -> Option<String> {
    for re in [&*TORZNAB_PATH, &*NEWZNAB_PATH] {
        if let Some(m) = re.captures(path) {
            return Some(m[1].to_string());
        }
    }
    equal_fold(path.trim_end_matches('/'), "/torznab/api").then(String::new)
}

pub fn is_torznab_path(path: &str) -> bool {
    indexer_from_path(path).is_some()
}

/// Фильтровать ли по трекеру. Отличие от Go: в пути Prowlarr
/// `/api/v1/indexer/1/newznab` id 1 — сводный индексатор, который объявляет
/// `/api/v1/indexer`, то есть все трекеры. Go считает `1` именем трекера, и
/// поиск по этому пути у него всегда пуст.
fn filters_by_tracker(path: &str, indexer: &str) -> bool {
    !is_aggregate_indexer(indexer) && !(indexer == "1" && NEWZNAB_PATH.is_match(path))
}

pub fn handle(s: &Server, req: &Request) -> Response {
    let Some(indexer) = indexer_from_path(&req.path) else {
        return Response::not_found();
    };
    let cfg = s.config();
    if !cfg.torznab.enable {
        return Response::not_found();
    }
    let method = req.method.as_str();
    if method != "GET" && method != "HEAD" {
        return Response::new(405).with_header("Allow", "GET, HEAD");
    }
    let q = req.query();
    let t = to_lower(q.get("t").trim());
    let api_url = absolute_url(req, &req.path);
    let origin = absolute_url(req, "");
    // Prowlarr проверяет индексатор запросом HEAD, прежде чем сохранить.
    if method == "HEAD" {
        return Response::xml(200, String::new());
    }
    match t.as_str() {
        "caps" => return Response::xml(200, caps_xml(&api_url)),
        "indexers" => {
            let configured = to_lower(&q.get("configured"));
            if !configured.is_empty() && configured != "true" {
                return Response::xml(200, format!("{XML_HEADER}<indexers></indexers>"));
            }
            return Response::xml(200, indexers_xml());
        }
        _ => {}
    }

    let query = first_query(&q, &["q", "query", "Query"]);
    let title = q.get("title");
    let title_original = q.get("title_original");
    let feed = req.id.nothing_to_search([&query, &title, &title_original]);
    if feed && !(matches!(req.id, IdQuery::No) && is_feed(&t, &q)) {
        return Response::xml(200, rss("", &origin, &api_url, 0, 0));
    }

    let key = cache::key_for(
        "torznab",
        &format!("{}|{}", to_lower(&indexer), req.raw_query),
    );
    if let Some(cached) = s.cache.get(&key) {
        return Response::xml(200, String::from_utf8_lossy(&cached).into_owned())
            .with_header("X-Cache", "HIT");
    }

    let tracker = filters_by_tracker(&req.path, &indexer).then_some(indexer.as_str());
    let (mut items, rqnum) = if feed {
        (latest(s, &t, &q, tracker), false)
    } else {
        let is_serial = parse_optional_int(&q, "is_serial", -1);
        let params = search_params(req, &q, query.clone(), is_serial);
        let mut res = search_with_fallbacks(s, params.clone());
        filter_by_season(&mut res.results, &q, &query);
        let mut episode = idsearch::episode_number(&query).filter(|_| params.by_id.is_some());
        // Аниме Sonarr ищет ещё и текстом «Dan Da Dan 05».
        if res.results.is_empty()
            && only_anime(&q)
            && let Some((name, n)) = split_episode(&query)
        {
            episode = Some(n);
            res = search_with_fallbacks(
                s,
                SearchParams {
                    query: name.into(),
                    ..params
                },
            );
        }
        if let Some(n) = episode {
            seasonfilter::filter_absolute(&mut res.results, n);
        }
        let items = match tracker {
            Some(tracker) => filter_by_tracker(res.results, tracker),
            None => res.results,
        };
        (items, res.rqnum)
    };
    // Без magnet клиенту скачивать нечего; отсекаем до окна, чтобы `total`
    // считал только то, что можно взять.
    items.retain(|it| to_lower(s_str(it.get("magnet"))).starts_with("magnet:"));
    let total = items.len();
    let (items, offset) = window(items, &q);
    let cat = assigned_category(&t, &q);
    let titles = req.id.titles();
    let style = ItemStyle {
        rqnum,
        assigned: &cat,
        enrich: cfg.torznab.enrich_titles,
        series: is_series_mode(&t) || only_series(&q),
        imdb: titles.as_ref().map_or("", |t| &t.imdb),
    };
    let body: String = items
        .into_iter()
        .map(|it| item_xml(s, it, &style))
        .collect();
    let body = rss(&body, &origin, &api_url, offset, total as i64);
    s.cache.set(key, body.clone().into_bytes());
    Response::xml(200, body)
}

/// Просит ли клиент ленту: режим известен, и нет параметра, по которому ищут.
/// Идентификатор, которого сервер не понимает (`tvdbid`), или сезон без названия —
/// это поиск, и выдать на него новинки значило бы ответить чужими раздачами.
fn is_feed(t: &str, q: &Values) -> bool {
    matches!(
        t,
        "" | "search" | "movie" | "moviesearch" | "tv" | "tvsearch"
    ) && q.keys().into_iter().all(|key| {
        let key = String::from_utf8_lossy(key);
        !SEARCH_KEYS.contains(&to_lower(&key).as_str()) || q.get(&key).trim().is_empty()
    })
}

/// Сколько раздач нужно ленте: на одну больше окна — по `total` клиент видит, что
/// есть следующая страница.
fn feed_size(q: &Values) -> usize {
    let (offset, limit) = window_bounds(q);
    offset.saturating_add(limit).min(FEED_DEPTH) as usize + 1
}

/// Лента: новые раздачи категорий клиента.
fn latest(s: &Server, t: &str, q: &Values, tracker: Option<&str>) -> Vec<Torrent> {
    let want = feed_size(q);
    let categories = requested_categories(q);
    let key = first_query(q, &["apikey", "apiKey"]);
    let mut items = s.db.latest(want, &key, |it| {
        (match t {
            "movie" | "moviesearch" => is_film(it),
            _ => !is_series_mode(t) || is_series(it),
        }) && (categories.is_empty() || categories.iter().any(|c| in_category(it, *c)))
            && tracker.is_none_or(|tracker| from_tracker(it, tracker))
    });
    // Клиент листает ленту, пока `pubDate` не станет старше последней виденной
    // раздачи, поэтому время здесь — то же, по которому лента отсортирована.
    for it in &mut items {
        let time = it.get("updateTime").cloned().unwrap_or_default();
        it.insert("createTime".into(), time);
    }
    items
}

fn is_series_mode(t: &str) -> bool {
    matches!(t, "tv" | "tvsearch")
}

fn requested_categories(q: &Values) -> Vec<i64> {
    first_query(q, &["cat", "category", "categories"])
        .split(',')
        .map(atoi)
        .filter(|n| *n > 0)
        .collect()
}

/// `t=search` только с категориями сериалов: так Sonarr ищет аниме текстом, а
/// Prowlarr — сериал.
fn only_series(q: &Values) -> bool {
    let categories = requested_categories(q);
    !categories.is_empty() && categories.iter().all(|c| (5000..6000).contains(c))
}

/// Просит ли клиент только аниме (`cat=5070`).
fn only_anime(q: &Values) -> bool {
    requested_categories(q) == [5070]
}

/// «Dan Da Dan 05» — название и сквозной номер серии, как его пишет Sonarr: не
/// короче двух цифр.
fn split_episode(query: &str) -> Option<(&str, i64)> {
    let (name, episode) = query.trim().rsplit_once(' ')?;
    let n = idsearch::episode_number(episode)?;
    (episode.len() > 1).then_some((name, n))
}

fn has_type(t: &Torrent, want: &[&str]) -> bool {
    strings_from(t.get("types"))
        .iter()
        .any(|x| want.contains(&x.as_str()))
}

/// Аниме без сезона и серий в названии — фильм; отдельного типа у него нет.
fn is_film(t: &Torrent) -> bool {
    has_type(t, &["movie", "multfilm", "documovie"])
        || has_type(t, &["anime"]) && seasonfilter::parse_title(s_str(t.get("title"))).is_none()
}

fn is_series(t: &Torrent) -> bool {
    has_type(
        t,
        &["serial", "multserial", "docuserial", "tvshow", "anime"],
    )
}

/// Раздача ленты в категории Newznab. Подкатегории качества (`2040`, `5040`) и
/// происхождения (`2010`, `5020`) — вся категория: клиенты шлют их списком, а
/// caps их не объявляют.
fn in_category(t: &Torrent, category: i64) -> bool {
    match category {
        5060 => has_type(t, &["sport"]),
        5070 => has_type(t, &["anime"]),
        5080 => has_type(t, &["docuserial", "documovie"]),
        2000..=2999 => is_film(t),
        5000..=5999 => is_series(t),
        _ => false,
    }
}

/// `offset` и `limit` запроса: по умолчанию 0 и 100, `limit` — не больше 1000.
fn window_bounds(q: &Values) -> (i64, i64) {
    let get = |k: &str| {
        q.first(k)
            .map(|v| atoi(&String::from_utf8_lossy(v)))
            .unwrap_or(0)
    };
    let limit = match get("limit") {
        n if n <= 0 => DEFAULT_LIMIT,
        n => n.min(MAX_LIMIT),
    };
    (get("offset").max(0), limit)
}

/// `applyTorznabWindow`.
fn window(items: Vec<Torrent>, q: &Values) -> (Vec<Torrent>, i64) {
    let (offset, limit) = window_bounds(q);
    if offset >= items.len() as i64 {
        return (Vec::new(), offset);
    }
    let items = items
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    (items, offset)
}

/// `assignedCategory`: категория из режима поиска главнее типов раздачи.
fn assigned_category(t: &str, q: &Values) -> String {
    match t {
        "tvsearch" | "tv" => return "5000".into(),
        "movie" | "moviesearch" => return "2000".into(),
        _ => {}
    }
    match q.first("cat") {
        Some(raw) => String::from_utf8_lossy(raw)
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .to_string(),
        None => String::new(),
    }
}

fn caps_xml(api_url: &str) -> String {
    format!(
        r#"{XML_HEADER}<caps>
  <server version="1.0" title="Ulov" strapline="Native Torznab API" email="info@localhost" url="{}"/>
  <limits max="{MAX_LIMIT}" default="{DEFAULT_LIMIT}"/>
  <searching>
    <search available="yes" supportedParams="q,imdbid"/>
    <tv-search available="yes" supportedParams="q,imdbid,season,ep"/>
    <movie-search available="yes" supportedParams="q,imdbid"/>
  </searching>
  <categories>
    <category id="2000" name="Movies"/>
    <category id="5000" name="TV"/>
    <category id="5070" name="TV/Anime"/>
  </categories>
</caps>"#,
        xml_escape(api_url.trim_end_matches('/'))
    )
}

fn indexers_xml() -> String {
    let mut b = format!("{XML_HEADER}<indexers>\n");
    b.push_str(&indexer_entry(
        "all",
        "Ulov (all trackers)",
        "Aggregated Ulov search across all configured trackers",
    ));
    for name in TRACKER_NAMES {
        b.push_str(&indexer_entry(name, name, &format!("Ulov tracker: {name}")));
    }
    b.push_str("</indexers>");
    b
}

fn indexer_entry(id: &str, title: &str, description: &str) -> String {
    format!(
        r#"  <indexer id="{}" configured="true">
    <title>{}</title>
    <description>{}</description>
    <link>https://github.com/trinity-aml/ulov</link>
    <language>ru-RU</language>
    <type>public</type>
  </indexer>
"#,
        xml_escape(id),
        xml_escape(title),
        xml_escape(description)
    )
}

/// `torznabRSS`: `offset` и `total` в `<torznab:response>` — по ним клиент видит следующую страницу.
fn rss(items: &str, origin: &str, api_url: &str, offset: i64, total: i64) -> String {
    format!(
        r#"{XML_HEADER}<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <atom:link href="{}" rel="self" type="application/rss+xml"/>
    <title>Ulov</title>
    <description>Torznab API</description>
    <link>{}/</link>
    <language>en-us</language>
    <category>search</category>
    <torznab:response offset="{offset}" total="{total}"/>
{items}  </channel>
</rss>"#,
        xml_escape(api_url.trim_end_matches('/')),
        xml_escape(origin.trim_end_matches('/')),
    )
}

/// Название для Sonarr: `Scrubs S01 / Клиника / Scrubs [1 сезон] …`, у аниме без
/// сезона — `[anidub] One Piece - 1127 / …`. Имя сериала он берёт от начала
/// строки до сезона, а «Клиника / Scrubs» для него — одно неизвестное имя;
/// сезон и серии русскими словами он не читает.
fn sonarr_title(t: &Torrent, tracker: &str, display: String) -> String {
    // «[SubsPlease] Dan Da Dan - 05 (1080p)» и так понятно.
    if !display.contains(" / ") && !CYRILLIC.is_match(&display) {
        return display;
    }
    // Имён бывает несколько: «Perfect World / Wanmei Shijie».
    let name = [t.get("originalname"), t.get("name")]
        .into_iter()
        .filter_map(|v| s_str(v).split(" / ").next())
        .map(str::trim)
        .find(|s| !s.is_empty());
    match (name, seasonfilter::series_mark(t)) {
        (Some(name), Some(SeriesMark::Season(mark))) => format!("{name} {mark} / {display}"),
        (Some(name), Some(SeriesMark::Absolute(episodes))) => {
            let tracker = tracker.split(',').next().unwrap_or_default().trim();
            format!("[{tracker}] {name} - {episodes} / {display}")
        }
        _ => display,
    }
}

/// Заголовок с озвучкой (`enrichTitles`): `Title | [voice1 voice2].rus`.
pub fn display_title(t: &Torrent, enrich: bool) -> (String, String) {
    let title = match s_str(t.get("title")) {
        "" => "Unknown".to_string(),
        s => s.to_string(),
    };
    let voices = strings_from(t.get("voices"));
    let display = if enrich && !voices.is_empty() {
        format!("{title} | [{}].rus", voices.join(" "))
    } else {
        title.clone()
    };
    (title, display)
}

/// `infoHashFromMagnet`.
pub fn info_hash_from_magnet(magnet: &str) -> String {
    INFO_HASH
        .captures(magnet)
        .map(|m| to_lower(&m[1]))
        .unwrap_or_default()
}

/// guid: infohash, а без него — MD5 заголовка, чтобы клиент не скачал строку повторно.
pub fn guid(infohash: &str, display: &str) -> String {
    if infohash.is_empty() {
        md5_hex(display)
    } else {
        infohash.to_string()
    }
}

/// Время публикации: `createTime`, а если его нет или оно раньше 2000 года — сейчас.
pub fn published(t: &Torrent) -> GoTime {
    let (when, offset) = filedb_time(t, "createTime");
    if when.is_zero() || gotime::year_at(when, offset) < 2000 {
        GoTime::now()
    } else {
        when
    }
}

/// Что общего у строк одного ответа.
struct ItemStyle<'a> {
    rqnum: bool,
    assigned: &'a str,
    enrich: bool,
    /// Ищут только сериалы (`t=tvsearch` или категории): названия — для Sonarr.
    series: bool,
    /// Номер IMDb из запроса; пусто — поиск не по нему.
    imdb: &'a str,
}

fn item_xml(s: &Server, mut t: Torrent, style: &ItemStyle) -> String {
    let ItemStyle {
        rqnum,
        assigned,
        enrich,
        ..
    } = *style;
    enrich_with_tracks(&mut t, &s.tracks);
    let (title, display) = display_title(&t, enrich);
    let magnet = s_str(t.get("magnet")).to_string();
    let details = normalize_detail_url(t.get("url"));
    let details = details.as_str().unwrap_or("");
    let tracker = match s_str(t.get("trackerName")) {
        "" => "jacred",
        x => x,
    };
    let seeders = s_int(t.get("sid"));
    let leechers = s_int(t.get("pir"));
    let peers = if leechers > 0 {
        seeders.wrapping_add(leechers)
    } else {
        seeders
    };
    let mut cat = assigned.to_string();
    if cat.is_empty()
        && let Some(first) = categories(&t).0.first()
    {
        cat = first.to_string();
    }
    if cat.is_empty() {
        cat = "2000".into();
    }
    let size = ulov_filedb::go_float_to_int(parse_size(&t));
    let infohash = info_hash_from_magnet(&magnet);
    let guid = guid(&infohash, &display);
    let display = if enrich && style.series {
        sonarr_title(&t, tracker, display)
    } else {
        display
    };
    let enclosure_type = if to_lower(&magnet).starts_with("magnet:") {
        "application/x-bittorrent;x-scheme-handler/magnet"
    } else {
        "application/x-bittorrent"
    };

    let mut attrs = String::new();
    let mut attr = |name: &str, value: &str| {
        if !value.is_empty() {
            attrs.push_str(&format!(
                "      <torznab:attr name=\"{name}\" value=\"{}\"/>\n",
                xml_escape(value)
            ));
        }
    };
    attr("magneturl", &magnet);
    attr("size", &size.to_string());
    attr("seeders", &seeders.to_string());
    if leechers > 0 {
        attr("leechers", &leechers.to_string());
    }
    attr("peers", &peers.to_string());
    attr("infohash", &infohash);
    // Как Jackett: у Sonarr раздача, название которой он не узнал, тогда всё
    // равно относится к сериалу.
    attr("imdb", style.imdb.trim_start_matches("tt"));
    attr("imdbid", style.imdb);
    attr("downloadvolumefactor", "1");
    attr("uploadvolumefactor", "1");
    attr("site", tracker);
    attr("category", &cat);
    for lang in languages(&title, tracker, &strings_from(t.get("languages"))) {
        attr("language", &lang);
    }
    if !rqnum {
        let year = s_int(t.get("relased"));
        if year > 0 {
            attr("year", &year.to_string());
        }
    }
    // Отличие от Go, где только `season` и только из записи: сезон — сначала из
    // названия, и серия, если она одна.
    let (season, episode) = seasonfilter::attrs(&t);
    for (name, n) in [("season", season), ("episode", episode)] {
        attr(name, &n.map(|n| n.to_string()).unwrap_or_default());
    }

    let comments = if to_lower(details).starts_with("http") {
        format!("\n      <comments>{}</comments>", xml_escape(details))
    } else {
        String::new()
    };
    format!(
        r#"    <item>
      <title>{}</title>
      <guid isPermaLink="false">{}</guid>
      <jackettindexer id="all">{}</jackettindexer>
      <link>{}</link>{comments}
      <pubDate>{}</pubDate>
      <category>{}</category>
      <size>{size}</size>
      <enclosure url="{}" length="{size}" type="{enclosure_type}"/>
{attrs}    </item>
"#,
        xml_escape(&display),
        xml_escape(&guid),
        xml_escape(tracker),
        xml_escape(&magnet),
        gotime::format_http_date(published(&t)),
        xml_escape(&cat),
        xml_escape(&magnet),
    )
}

/// `torznabLanguages`: язык по алфавиту заголовка первым, затем языки записи.
/// toloka и mazepa — украинские трекеры с кириллицей в заголовках.
///
/// Отличия от Go (как в C#-jacred, `torznablang.rs`): английские названия
/// языков вместо кодов, остальные — по порядку, а не как в записи; украинский
/// первым и у сводной раздачи, если все её трекеры украинские («toloka,
/// mazepa»). Go сравнивает с toloka и mazepa всю строку, и у сводной раздачи
/// первым у него русский или английский.
fn languages(title: &str, tracker: &str, known: &[String]) -> Vec<String> {
    let primary = if torznablang::is_ukrainian_tracker(tracker) {
        "ukr"
    } else if !CYRILLIC.is_match(title) && title.bytes().any(|b| b.is_ascii_alphabetic()) {
        "eng"
    } else {
        "rus"
    };
    torznablang::resolve(primary, known)
}

#[cfg(test)]
mod tests {
    use super::{feed_size, languages, window_bounds};

    fn langs(title: &str, tracker: &str, known: &[&str]) -> Vec<String> {
        let known: Vec<String> = known.iter().map(|s| s.to_string()).collect();
        languages(title, tracker, &known)
    }

    #[test]
    fn the_window_and_the_feed_have_limits() {
        for (query, window, feed) in [
            ("", (0, 100), 101),
            ("limit=0&offset=-1", (0, 100), 101),
            ("limit=1000", (0, 1000), 1001),
            ("limit=1001&offset=5", (5, 1000), 1006),
            ("limit=100&offset=2900", (2900, 100), 3001),
            ("limit=100&offset=2901", (2901, 100), 3001),
            ("offset=9223372036854775807", (i64::MAX, 100), 3001),
        ] {
            let q = ulov_filedb::gourl::parse_query(query);
            assert_eq!(window_bounds(&q), window, "{query}");
            assert_eq!(feed_size(&q), feed, "{query}");
        }
    }

    #[test]
    fn alphabet_guess_first() {
        assert_eq!(langs("Игра престолов", "rutracker", &[]), ["Russian"]);
        assert_eq!(langs("Game of Thrones", "rutracker", &[]), ["English"]);
        // Ни кириллицы, ни латиницы — русский, как в Go.
        assert_eq!(langs("1917", "rutor", &[]), ["Russian"]);
        assert_eq!(
            langs("Игра престолов / Game of Thrones", "nnmclub", &["eng"]),
            ["Russian", "English"]
        );
        assert_eq!(
            langs("The Matrix", "rutor", &["eng", "rus", "rus"]),
            ["English", "Russian"]
        );
    }

    #[test]
    fn ukrainian_trackers_only() {
        assert_eq!(
            langs("Гра престолів / Game of Thrones", "mazepa", &["ukr", "eng"]),
            ["Ukrainian", "English"]
        );
        assert_eq!(langs("Game of Thrones", " Toloka ", &[]), ["Ukrainian"]);
        assert_eq!(
            langs("Дюна / Dune", "toloka, mazepa", &["ukr", "rus"]),
            ["Ukrainian", "Russian"]
        );
        assert_eq!(
            langs("Дюна / Dune", "rutor, toloka", &["ukr"]),
            ["Russian", "Ukrainian"]
        );
        assert_eq!(
            langs("Dune", "toloka, rutor", &["ukr"]),
            ["English", "Ukrainian"]
        );
    }

    #[test]
    fn codes_are_normalised() {
        assert_eq!(
            langs(
                "Амели / Le Fabuleux destin d'Amélie Poulain",
                "rutracker",
                &[
                    " RUS ", "fre", "fra", "en-US", "und", "mul", "zxx", "qaa", "kur", "pt_BR",
                    "!!"
                ]
            ),
            ["Russian", "English", "French", "Portuguese", "kur"]
        );
    }
}
