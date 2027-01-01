//! knaben: поиск-агрегатор с JSON API (`POST <хост>/v1`). Порт `cron/knaben`
//! из jacred-go.
//!
//! Одна операция — `parse`: до 10 страниц по `size` раздач (не больше 300),
//! новые по дате, с фильтром по категориям, строке поиска и давности. magnet
//! обычно в ответе; если его нет, он берётся из `.torrent` по `link`. Имя и
//! год выводятся из названия релиза шаблонами Go. Ответ читается с
//! семантикой `encoding/json` ([`crate::gojson`]): негодный JSON — ошибка.
//!
//! Отличие от Go: раздача, которая уже записана парсером самого трекера,
//! пропускается.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;
use ulov_config::TrackerSettings;
use ulov_fetch::FetchOptions;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::tracks::info_hash_from_magnet;
use ulov_filedb::{
    Draft, Torrent, as_string, gostr, gourl, merge_torrent, name_to_hash, search_name,
};

use crate::aniliberty::format_size;
use crate::gojson::{self, go_decode_struct};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::go_replace;
use crate::torrent::torrent_to_magnet;
use crate::{CronError, Ctx, ParseResult, ParserLog, RunFlag, Saved};

const TRACKER: &str = "knaben";
/// `minAPIDelayMs`: пауза перед запросом к API и скачиванием не короче.
const MIN_API_DELAY_MS: i64 = 500;
const MAX_SIZE: i64 = 300;
const MAX_PAGES: i64 = 10;
const DEFAULT_CATEGORIES: [i64; 18] = [
    2000000, 2001000, 2002000, 2003000, 2004000, 2005000, 2006000, 2007000, 2008000, 3000000,
    3001000, 3002000, 3003000, 3004000, 3005000, 3006000, 3007000, 3008000,
];

macro_rules! go_re {
    ($name:ident, $pattern:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pattern));
    };
}

go_re!(YEAR_STANDALONE, r"\b(19|20)\d{2}\b");
go_re!(CLEAN_BRACKETS, r"\[[^\]]*\]");
go_re!(SERIES_MATCH, r"(?i)^(.+?)\s+S\d{1,2}E\d{1,2}\b");
go_re!(YEAR_BRACKET, r"[\(\[](\d{4})[\)\]]");
go_re!(
    SXXEXX,
    r"(?i)\b(S\d{1,2}E\d{1,2}|S\d{1,2}E?\d{0,2}|E\d{1,2}|\d{1,2}x\d{1,2})\b"
);
go_re!(SEASON_WORD, r"(?i)(?:^|\s)(Сезон|Season)\s*\d{1,2}\b.*$");
go_re!(QUALITY_WORD, r"(?i)\b(2160p|1080p|720p|480p)\b");
go_re!(HDR_WORD, r"(?i)\b(HDR10?|DV|HDR|SDR|10bit)\b");
go_re!(
    SOURCE_WORD,
    r"(?i)\b(WEB[-\s]?DL|WEB[-\s]?Rip|WEB\b|BDRip|BDRemux|HDRip|BluRay|BRRip|DVDRip|HDTV)\b"
);
go_re!(
    CODEC_WORD,
    r"(?i)\b(x264|x265|xvid|h\.?264|h\.?265|hevc|avc|aac|ac3|dts)\b"
);
go_re!(
    SERVICE_WORD,
    r"(?i)\b(AMZN|NF|DS4K|DD\s*5\s*1|DD5\.?1|DDPA|DDP5\.?1|Atmos|DDP?\s*5\.?1|playWEB)\b"
);
go_re!(SUB_WORD, r"(?i)\b(ESub|Sub)\b");
go_re!(RELEASE_GROUP, r"(?i)[.\s]+-\s*[A-Za-z0-9][A-Za-z0-9.-]*$");
go_re!(MULTI_SPACE, r"\s{2,}");
go_re!(BRACKET_PIPE, r"[\[\]|]");
go_re!(RES_2160, r"(?i)\b2160p\b");
go_re!(RES_1080, r"(?i)\b1080p\b");
go_re!(RES_720, r"(?i)\b720p\b");
go_re!(DOT_HDR, r"(?i)\.(HDR10?)\b");
go_re!(DOLBY_VISION, r"(?i)(dolby\s*vision|10-?bit)");
go_re!(HDR_PRESENT, r"(?i)(\.|[\[,]| )hdr");
go_re!(TRACKER_SUFFIX, r"\s*\|\s+[^|]+$");

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
}

/// Параметры `/cron/knaben/parse` (`from`, `size`, `pages`, `query`,
/// `hours`, `orderBy`, `categories`).
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub from: i64,
    pub size: i64,
    pub pages: i64,
    /// Байтами: негодный UTF-8 из адреса уходит в тело как у `json.Marshal`.
    pub query: Vec<u8>,
    pub hours: i64,
    pub order_by: String,
    pub categories: String,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            busy: AtomicBool::new(false),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.knaben.clone()
    }

    /// `apiDelay`: `parseDelay`, но не меньше 500 мс. Нижняя граница — пауза,
    /// зашитая в парсере (в тестах пропускается).
    async fn api_delay(&self) {
        let ms = self.settings().parse_delay;
        if ms > MIN_API_DELAY_MS {
            self.ctx.delay(ms).await;
        } else {
            self.ctx
                .fixed_pause(Duration::from_millis(MIN_API_DELAY_MS as u64))
                .await;
        }
    }

    /// `Parse`. Ошибка страницы обрывает прогон, и уже полученное не
    /// записывается; ошибка записи не возвращается.
    pub async fn parse(&self, q: Query) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.settings().host.trim().is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }
        let size = q.size.clamp(1, MAX_SIZE);
        let pages = q.pages.clamp(1, MAX_PAGES);
        let categories = parse_categories(&q.categories);
        let query = gojson::trim_space_bytes(&q.query);
        let order_by = if q.order_by.trim().is_empty() {
            "date"
        } else {
            q.order_by.as_str()
        };
        // Go-шный int: переполнение заворачивается.
        let seconds = if q.hours > 0 {
            q.hours.wrapping_mul(3600)
        } else {
            0
        };
        let mut res = ParseResult::with_status("ok");
        let mut all = Vec::new();
        for page in 0..pages {
            let from = q.from.wrapping_add(page.wrapping_mul(size));
            let batch = match self
                .fetch_page(from, size, seconds, query, order_by, &categories)
                .await
            {
                Ok(b) => b,
                Err(e) => return Err((res, e)),
            };
            if batch.is_empty() {
                break;
            }
            let n = batch.len();
            all.extend(batch);
            res.fetched += n;
            if (n as i64) < size {
                break;
            }
        }
        if all.is_empty() {
            return Ok(res);
        }
        res.add(self.save(all).await);
        tracing::info!(
            "knaben: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `fetchPage`: одна страница API, уже переведённая в записи базы.
    async fn fetch_page(
        &self,
        from: i64,
        size: i64,
        seconds: i64,
        query: &[u8],
        order_by: &str,
        categories: &[i64],
    ) -> Result<Vec<Torrent>, CronError> {
        let body = request_body(from, size, seconds, query, order_by, categories);
        self.api_delay().await;
        let ts = self.settings();
        let url = format!("{}/v1", ts.host.trim_end_matches('/'));
        let options = FetchOptions {
            method: "POST".into(),
            body: body.into_bytes(),
            content_type: "application/json".into(),
            ..FetchOptions::default()
        };
        let res = self
            .ctx
            .fetcher
            .request(&url, &ts, options)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Err(CronError::new(format!("knaben api status {}", res.status)));
        }
        let parsed = gojson::unmarshal::<ApiResponse>(&res.body)
            .map_err(|e| CronError::new(e.to_string()))?;
        let now = GoTime::now();
        Ok(parsed.hits.iter().filter_map(|h| map_hit(h, now)).collect())
    }

    /// `saveTorrents`. Раздача без magnet берёт его из `.torrent` по `link`
    /// (новая, сменилось название или magnet в базе нет); не вышло — `failed`.
    /// Ошибка чтения бакета обрывает запись: счётчики на этот момент, и ни
    /// один бакет не сохраняется.
    async fn save(&self, torrents: Vec<Torrent>) -> Saved {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.knaben.log,
        );
        let mut n = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        for mut incoming in torrents {
            let key = name_to_hash(
                &as_string(incoming.get("name")),
                &as_string(incoming.get("originalname")),
            );
            if key == ":" || key.trim().is_empty() {
                n.skipped += 1;
                continue;
            }
            if !buckets.contains_key(&key) {
                let Ok(b) = self.ctx.open_draft(&key).await else {
                    return n;
                };
                buckets.insert(key.clone(), b);
            }
            let details = as_string(incoming.get("url")).into_owned();
            if details.is_empty() {
                n.skipped += 1;
                continue;
            }
            let shared = incoming.remove("_knaben_shared_details").is_some();
            let api_hash = incoming.remove("_knaben_hash");
            let field = |t: Option<&Torrent>, k: &str| {
                t.map(|t| as_string(t.get(k)).trim().to_string())
                    .unwrap_or_default()
            };
            let mut hash = if shared {
                info_hash_from_magnet(&field(Some(&incoming), "magnet"))
                    .or_else(|| api_hash.as_ref().and_then(Value::as_str).map(str::to_owned))
            } else {
                None
            };
            // Для общей страницы сначала узнаём хеш: иначе при одинаковых
            // названиях можно принять старый magnet за новый.
            if shared && hash.is_none() && field(Some(&incoming), "magnet").is_empty() {
                let magnet = self.download_magnet(&field(Some(&incoming), "_sn")).await;
                if magnet.is_empty() {
                    n.failed += 1;
                    continue;
                }
                hash = info_hash_from_magnet(&magnet);
                incoming.insert("magnet".into(), Value::from(magnet));
            }
            let bucket = &buckets[&key];
            let url = if shared {
                release_url(bucket, &details, hash.as_deref())
            } else {
                details
            };
            incoming.insert("url".into(), Value::from(url.clone()));
            let exists = bucket.contains_key(&url);
            let existing = bucket.get(&url).cloned().flatten();
            // Адреса у поисковика чужие. Раздачу, которую записал парсер самого
            // трекера, не трогаем: иначе они переписывали бы её друг у друга.
            let owner = existing.as_ref().map(|t| as_string(t.get("trackerName")));
            if owner.is_some_and(|o| !o.is_empty() && o != TRACKER) {
                n.skipped += 1;
                continue;
            }
            let need_magnet = field(Some(&incoming), "magnet").is_empty()
                && (!exists
                    || field(existing.as_deref(), "title") != field(Some(&incoming), "title")
                    || field(existing.as_deref(), "magnet").is_empty());
            if need_magnet {
                let magnet = self.download_magnet(&field(Some(&incoming), "_sn")).await;
                if magnet.is_empty()
                    || (shared
                        && hash.as_ref().is_some_and(|expected| {
                            info_hash_from_magnet(&magnet).as_ref() != Some(expected)
                        }))
                {
                    n.failed += 1;
                    continue;
                }
                incoming.insert("magnet".into(), Value::from(magnet));
            }
            incoming.remove("_sn");
            let had_record = existing.is_some();
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            let bucket = buckets.get_mut(&key).expect("bucket");
            if !r.changed {
                // Как в Go: запись в бакете меняется на месте.
                if had_record && let Some(t) = r.torrent {
                    bucket.insert(url, Some(t));
                }
                n.skipped += 1;
                continue;
            }
            changed.insert(key, file_time(r.torrent.as_deref()));
            bucket.insert(url.clone(), r.torrent);
            let title = as_string(incoming.get("title"));
            if r.is_new {
                plog.added(&url, &title);
                n.added += 1;
            } else {
                plog.updated(&url, &title);
                n.updated += 1;
            }
        }
        // Ошибка — в журнале: в ответ её, как и в Go, не пишем.
        let _ = self.ctx.save_drafts(buckets, changed).await;
        n
    }

    async fn download_magnet(&self, url: &str) -> String {
        if gostr::to_lower(url).starts_with("http") {
            self.api_delay().await;
            if let Ok(data) = self.download(url).await {
                return torrent_to_magnet(&data).unwrap_or_default();
            }
        }
        String::new()
    }

    /// `download`: `.torrent` обычным запросом; ответ не 2xx — ошибка.
    async fn download(&self, url: &str) -> Result<Vec<u8>, CronError> {
        let res = self
            .ctx
            .fetcher
            .get(url, &self.settings())
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Err(CronError::new(format!("download status {}", res.status)));
        }
        Ok(res.body)
    }
}

/// Тело запроса — `json.Marshal(apiRequest)`: поля по порядку структуры,
/// пустые `omitempty` пропускаются, строки экранируются как у Go.
pub fn request_body(
    from: i64,
    size: i64,
    seconds: i64,
    query: &[u8],
    order_by: &str,
    categories: &[i64],
) -> String {
    let mut out = String::from("{");
    if !query.is_empty() {
        out.push_str("\"query\":\"");
        gojson::write_bytes(&mut out, query);
        out.push('"');
        out.push_str(",\"search_field\":\"title\",");
    }
    if !categories.is_empty() {
        let list: Vec<String> = categories.iter().map(i64::to_string).collect();
        out.push_str(&format!("\"categories\":[{}],", list.join(",")));
    }
    out.push_str("\"order_by\":");
    gojson::write_string(&mut out, order_by_allowed(order_by));
    out.push_str(&format!(
        ",\"order_direction\":\"desc\",\"from\":{from},\"size\":{size},\"hide_unsafe\":true,\"hide_xxx\":true"
    ));
    if seconds > 0 {
        out.push_str(&format!(",\"seconds_since_last_seen\":{seconds}"));
    }
    out.push('}');
    out
}

/// У источников с общей страницей релизов сохраняем прежний URL для первой
/// раздачи, а при коллизии используем стабильный фрагмент с infohash.
/// HTTP-адрес страницы остаётся прежним; миграция старых бакетов не нужна.
fn release_url(bucket: &Draft, details: &str, hash: Option<&str>) -> String {
    let Some(hash) = hash else {
        return details.to_owned();
    };
    let separator = if details.contains('#') { "&" } else { "#" };
    let variant = format!("{details}{separator}ulov-btih={hash}");
    if let Some(record) = bucket.get(details).and_then(Option::as_deref)
        && let Some(old_hash) = info_hash_from_magnet(&as_string(record.get("magnet")))
    {
        if old_hash == hash {
            return details.to_owned();
        }
        return variant;
    }
    if bucket.contains_key(&variant) {
        variant
    } else {
        details.to_owned()
    }
}

/// `mapHit`: раздача API — запись базы. Без названия или адреса — `None`.
pub fn map_hit(h: &Hit, now: GoTime) -> Option<Torrent> {
    if h.title.trim().is_empty() {
        return None;
    }
    let types = types_from_category_id(&h.category_id);
    let mut detail_url = h.details.trim().to_string();
    if detail_url.is_empty() {
        detail_url = h.link.trim().to_string();
    }
    if detail_url.is_empty() && !h.id.trim().is_empty() {
        detail_url = format!(
            "https://knaben.xyz/?id={}",
            gourl::query_escape(h.id.trim().as_bytes())
        );
    }
    if detail_url.is_empty() {
        return None;
    }
    let title = html_decode(&h.title).trim().to_string();
    let mut create_time = parse_date(&h.date);
    if create_time.is_zero() {
        create_time = parse_date(&h.last_seen);
    }
    if create_time.is_zero() {
        create_time = now;
    }
    let mut update_time = parse_date(&h.last_seen);
    if update_time.is_zero() {
        update_time = create_time;
    }
    let (name, relased) = parse_name_and_year(&title);
    let mut title = build_title_for_filedb(&title);
    if !h.tracker.trim().is_empty() && !title.contains(h.tracker.as_str()) {
        title = format!("{title} | {}", h.tracker.trim());
    }
    let mut res = TorrentRecord {
        tracker_name: TRACKER.into(),
        types,
        url: detail_url,
        title: title.clone(),
        sid: h.seeders,
        pir: h.peers,
        size: h.bytes,
        size_name: format_size(h.bytes),
        create_time: gotime::format_rfc3339_nano(create_time),
        update_time: gotime::format_rfc3339_nano(update_time),
        magnet: h.magnet_url.trim().to_string(),
        original_name: name.clone(),
        relased,
        quality: quality_from_title(&title)
            .unwrap_or_else(|| quality_from_category_id(&h.category_id)),
        search_orig: search_name(&name),
        name,
        ..TorrentRecord::default()
    }
    .to_map();
    // YTS возвращает один details URL для разных вариантов одного фильма.
    // Служебные поля используются только при сохранении, не попадают в базу.
    if !h.details.trim().is_empty()
        && (h.tracker.trim().eq_ignore_ascii_case("YTS")
            || h.tracker_id.trim().eq_ignore_ascii_case("yts"))
    {
        res.insert("_knaben_shared_details".into(), Value::Bool(true));
        if let Some(hash) =
            info_hash_from_magnet(&format!("magnet:?xt=urn:btih:{}", h.hash.trim()))
        {
            res.insert("_knaben_hash".into(), Value::from(hash));
        }
    }
    if h.magnet_url.trim().is_empty() && !h.link.trim().is_empty() {
        res.insert("_sn".into(), Value::from(h.link.trim()));
    }
    Some(res)
}

/// `parseCategories`: числа через `,`, `;` или пробел (`strconv.Atoi`);
/// ни одного — категории по умолчанию.
pub fn parse_categories(s: &str) -> Vec<i64> {
    if s.trim().is_empty() {
        return DEFAULT_CATEGORIES.to_vec();
    }
    let out: Vec<i64> = s
        .split([',', ';', ' '])
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.trim().parse::<i64>().ok())
        .collect();
    if out.is_empty() {
        DEFAULT_CATEGORIES.to_vec()
    } else {
        out
    }
}

/// `orderByAllowed`: `seeders` и `peers`, остальное — `date`.
pub fn order_by_allowed(v: &str) -> &'static str {
    match gostr::to_lower(v.trim()).as_str() {
        "seeders" => "seeders",
        "peers" => "peers",
        _ => "date",
    }
}

/// `typesFromCategoryID`: первая категория из 2xxxxxx — сериал, из 3xxxxxx —
/// фильм; иначе оба.
pub fn types_from_category_id(ids: &[i64]) -> Vec<String> {
    for id in ids {
        if (2_000_000..3_000_000).contains(id) {
            return vec!["serial".into()];
        }
        if (3_000_000..4_000_000).contains(id) {
            return vec!["movie".into()];
        }
    }
    vec!["movie".into(), "serial".into()]
}

/// Разрешение из названия — осознанное отличие от Go, который смотрит только на
/// категорию: на живом API у трети раздач она с названием расходится.
fn quality_from_title(title: &str) -> Option<i64> {
    let all = [(&RES_2160, 2160), (&RES_1080, 1080), (&RES_720, 720)];
    all.iter().find(|(r, _)| r.is_match(title)).map(|(_, q)| *q)
}

/// `qualityFromCategoryID`: первая категория с разрешением, иначе 480.
pub fn quality_from_category_id(ids: &[i64]) -> i64 {
    for id in ids {
        match id {
            2003000 | 3003000 => return 2160,
            2001000 | 3001000 => return 1080,
            2002000 | 3002000 => return 720,
            _ => {}
        }
    }
    480
}

/// Go-шный `strings.TrimRight(s, cutset)`.
fn trim_right<'a>(s: &'a str, cutset: &str) -> &'a str {
    s.trim_end_matches(|c| cutset.contains(c))
}

/// `parseNameAndYear`: имя и год из названия релиза.
pub fn parse_name_and_year(title: &str) -> (String, i64) {
    let title = title.trim();
    if title.is_empty() {
        return (String::new(), 0);
    }
    let mut name = TRACKER_SUFFIX.replace_all(title, "").trim().to_string();
    if name.is_empty() {
        return (title.to_string(), 0);
    }
    let mut relased = 0;
    if let Some(c) = YEAR_BRACKET.captures(&name) {
        let whole = c.get(0).expect("match");
        relased = c[1].parse().unwrap_or(0);
        if whole.start() > 0 {
            name = trim_right(&name[..whole.start()], " /-|")
                .trim()
                .to_string();
        }
    } else if let Some(m) = YEAR_STANDALONE.find(&name) {
        relased = m.as_str().parse().unwrap_or(0);
        name = YEAR_STANDALONE.replace_all(&name, "").trim().to_string();
    }
    let name = clean_title_for_search(&name);
    if name.is_empty() {
        return (title.to_string(), relased);
    }
    (name, relased)
}

/// `cleanTitleForSearch`: название без скобок, сезона, качества, источника,
/// кодеков и группы. Ничего не осталось — исходная строка.
pub fn clean_title_for_search(title: &str) -> String {
    if title.trim().is_empty() {
        return title.to_string();
    }
    let mut t = CLEAN_BRACKETS.replace_all(title.trim(), " ").into_owned();
    if let Some(m) = SERIES_MATCH.captures(&t).and_then(|c| c.get(1))
        && !m.as_str().is_empty()
    {
        t = m.as_str().trim().to_string();
    } else {
        if let Some(m) = YEAR_BRACKET.find(&t)
            && m.start() > 0
        {
            t.truncate(m.start());
        }
        t = SXXEXX.replace_all(&t, "").into_owned();
        t = SEASON_WORD.replace_all(&t, "").into_owned();
    }
    for r in [
        &QUALITY_WORD,
        &HDR_WORD,
        &SOURCE_WORD,
        &CODEC_WORD,
        &SERVICE_WORD,
        &SUB_WORD,
    ] {
        t = r.replace_all(&t, "").into_owned();
    }
    t = t.replace('.', " ");
    t = BRACKET_PIPE.replace_all(&t, " ").into_owned();
    t = MULTI_SPACE.replace_all(&t, " ").into_owned();
    t = trim_right(t.trim(), " /-|").to_string();
    t = RELEASE_GROUP.replace_all(&t, "").into_owned();
    t = trim_right(t.trim(), " -").to_string();
    if t.trim().is_empty() {
        return title.to_string();
    }
    t
}

/// `buildTitleForFileDB`: разрешение в нижнем регистре, `.HDR` через
/// пробел, Dolby Vision и 10 бит без HDR — « HDR» в конце.
pub fn build_title_for_filedb(title: &str) -> String {
    if title.trim().is_empty() {
        return title.to_string();
    }
    let mut t = title.trim().to_string();
    t = RES_2160.replace_all(&t, "2160p").into_owned();
    t = RES_1080.replace_all(&t, "1080p").into_owned();
    t = RES_720.replace_all(&t, "720p").into_owned();
    t = DOT_HDR.replace_all(&t, " $1").into_owned();
    if DOLBY_VISION.is_match(&t) && !HDR_PRESENT.is_match(&t) {
        t += " HDR";
    }
    t
}

/// `parseDate`: RFC 3339, `2006-01-02 15:04:05` или `2006-01-02` (UTC);
/// пустая или негодная строка — нулевое время.
pub fn parse_date(s: &str) -> GoTime {
    let s = s.trim();
    if s.is_empty() {
        return gotime::ZERO;
    }
    gotime::parse_rfc3339_strict(s)
        .or_else(|| gotime::parse_space_datetime(s))
        .or_else(|| parse_date_only(s))
        .unwrap_or(gotime::ZERO)
}

/// `time.Parse("2006-01-02", s)`: ровно дата, полночь UTC.
pub(crate) fn parse_date_only(s: &str) -> Option<GoTime> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let d = &b[r];
        d.iter()
            .all(u8::is_ascii_digit)
            .then(|| d.iter().fold(0i64, |acc, c| acc * 10 + i64::from(c - b'0')))
    };
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&m) || d < 1 || d > gotime::month_days(y, m) {
        return None;
    }
    Some(gotime::utc_midnight(y, m, d))
}

/// `fileTime`: `updateTime`, затем `createTime` записи (RFC 3339), иначе
/// сейчас.
fn file_time(t: Option<&Torrent>) -> GoTime {
    if let Some(t) = t {
        for key in ["updateTime", "createTime"] {
            let s = as_string(t.get(key));
            let s = s.trim();
            if s.is_empty() {
                continue;
            }
            if let Some(tm) = gotime::parse_rfc3339_strict(s) {
                return tm;
            }
        }
    }
    GoTime::now()
}

/// `htmlDecode`: пять сущностей за один проход.
fn html_decode(s: &str) -> String {
    go_replace(
        s,
        &[
            ("&amp;", "&"),
            ("&quot;", "\""),
            ("&#39;", "'"),
            ("&lt;", "<"),
            ("&gt;", ">"),
        ],
    )
}

#[derive(Default)]
pub struct ApiResponse {
    pub hits: Vec<Hit>,
}

#[derive(Default)]
pub struct Hit {
    pub title: String,
    pub bytes: i64,
    pub seeders: i64,
    pub peers: i64,
    pub magnet_url: String,
    pub link: String,
    pub details: String,
    pub category: String,
    pub category_id: Vec<i64>,
    pub date: String,
    pub last_seen: String,
    pub tracker: String,
    pub tracker_id: String,
    pub id: String,
    pub hash: String,
}

go_decode_struct!(ApiResponse, "a knaben API response", { "hits" => hits });
go_decode_struct!(Hit, "a knaben hit", {
    "title" => title,
    "bytes" => bytes,
    "seeders" => seeders,
    "peers" => peers,
    "magnetUrl" => magnet_url,
    "link" => link,
    "details" => details,
    "category" => category,
    "categoryId" => category_id,
    "date" => date,
    "lastSeen" => last_seen,
    "tracker" => tracker,
    "trackerId" => tracker_id,
    "id" => id,
    "hash" => hash,
});

#[cfg(test)]
#[path = "knaben_tests.rs"]
mod tests;
