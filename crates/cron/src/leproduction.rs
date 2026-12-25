//! leproduction (le-production.tv): озвучка аниме, дорам, фильмов и
//! мультфильмов, без входа. Порт `cron/leproduction` из jacred-go.
//!
//! Одна операция — `parse`: шесть разделов, страницы с 1 до `limit_page`
//! (или до последней по ссылкам `/page/N/` первой страницы). Со страницы
//! списка качаются все страницы раздач, затем записи страницы пишутся разом.
//! На странице раздачи несколько торрентов; номера — из ссылок
//! `index.php?do=download&id=N` (или блоков `torrent_N_info`), сиды, размер,
//! качество и magnet — из окна ±20 000 байт вокруг блока, так что у
//! соседних блоков они берутся у первого. Код ответа не проверяется.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::Value;
use ulov_config::TrackerSettings;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{
    Bucket, Draft, Torrent, as_string, go_float_to_int, gostr, merge_torrent, name_to_hash,
    search_name,
};

use crate::gojson::go_lossy_utf8;
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, html_unescape};
use crate::{Ctx, ParseResult, ParserLog, Reply, RunFlag, Saved};

const TRACKER: &str = "leproduction";
/// Разделы и типы их раздач (`catTypes`). В Go это карта, и разделы
/// обходятся в случайном порядке; здесь — по имени.
const CATEGORIES: [(&str, &str); 6] = [
    ("anime", "anime"),
    ("cartoon", "multserial"),
    ("dorama", "serial"),
    ("film", "movie"),
    ("fulcartoon", "multfilm"),
    ("serial", "serial"),
];
/// Окно вокруг блока торрента в обе стороны (`takeAround(..., 20000)`).
const AROUND: usize = 20_000;

macro_rules! go_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

go_re!(
    SHORT_IMG,
    r#"(?i)<a\s+class="short-img"\s+href="(?P<url>(?:https?://[^"]+)?/[^"]+?\.html)""#
);
go_re!(
    H3_LINK,
    r#"(?i)<h3>\s*<a\s+href="(?P<url>(?:https?://[^"]+)?/[^"]+?\.html)""#
);
go_re!(PAGE_NUM, r"(?i)/page/([0-9]+)/");
go_re!(
    NAME_RU,
    r#"(?is)Русское\s+название:\s*</div>\s*<div[^>]*class="info-desc"[^>]*>\s*([^<]+)\s*</div>"#
);
go_re!(
    NAME_EN,
    r#"(?is)Оригинальное\s+название:\s*</div>\s*<div[^>]*class="info-desc"[^>]*>\s*([^<]+)\s*</div>"#
);
go_re!(H1, r"(?i)<h1>([^<]+)</h1>");
go_re!(
    YEAR,
    r#"(?i)info-label">Год выпуска:</div>\s*<div[^>]*class="info-desc"[^>]*>\s*<a[^>]*>(\d{4})</a>"#
);
go_re!(
    DOWNLOAD_ID,
    r"(?i)index\.php\?do=download&(?:amp;)?id=(\d+)"
);
go_re!(TORRENT_INFO, r#"(?i)id\s*=\s*"torrent_(\d+)_info""#);
go_re!(MAGNET_HREF, r#"(?i)href\s*=\s*"(magnet:[^"]+)""#);
go_re!(MAGNET_RAW, r#"(?i)(magnet:[^\s"'<]+)"#);
go_re!(
    FILE_NAME,
    r#"(?is)class="info_d1-le"[^>]*>\s*([^<]+)\s*</div>"#
);
go_re!(
    SID_LE,
    r#"(?i)Раздают:\s*</b>\s*<span[^>]*class="li_distribute_m-le"[^>]*>\s*([0-9]+)\s*</span>"#
);
go_re!(
    PIR_LE,
    r#"(?i)Качают:\s*</b>\s*<span[^>]*class="li_swing_m-le"[^>]*>\s*([0-9]+)\s*</span>"#
);
go_re!(
    SIZE_LE,
    r"(?i)Размер:\s*<span[^>]*>\s*([0-9]+(?:[.,][0-9]+)?)\s*(Mb|Gb|Tb)\s*</span>"
);
go_re!(QUALITY, r"(?i)\b([0-9]{3,4}p)\b");
go_re!(
    EPISODE,
    r"(?i)\[([0-9]+(?:\s*[-,]\s*[0-9]+)*\s+из\s+[0-9]+)\]"
);
go_re!(TITLE_TAIL, r"\s*/\s*.*$");

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
}

/// Ответ `/cron/leproduction/parse`: ошибок в нём не бывает.
pub fn reply(res: ParseResult) -> Reply {
    ParseResult::reply(Ok(res))
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            busy: AtomicBool::new(false),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.leproduction.clone()
    }

    /// `Parse`. Ошибка запроса списка — страница пропускается; бакет, который
    /// не прочитался, — все записи страницы `failed`. `parseDelay` — перед
    /// каждой страницей раздела, кроме первой.
    pub async fn parse(&self, limit_page: i64) -> ParseResult {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return ParseResult::with_status("work");
        };
        let host = self.settings().host.trim_end_matches('/').to_string();
        if host.is_empty() {
            return ParseResult::with_status("config missing");
        }
        let mut res = ParseResult::with_status("ok");
        for (cat, kind) in CATEGORIES {
            let total = if limit_page > 0 {
                limit_page
            } else {
                self.detect_last_page(&host, cat).await
            };
            for page in 1..=total {
                if page > 1 {
                    self.ctx.delay(self.settings().parse_delay).await;
                }
                let page_url = if page > 1 {
                    format!("{host}/{cat}/page/{page}/")
                } else {
                    format!("{host}/{cat}/")
                };
                let Some(items) = self.parse_page(&page_url, &host, kind).await else {
                    continue;
                };
                let n = items.len();
                res.fetched += n;
                match self.save(items, &host).await {
                    Some(saved) => {
                        tracing::info!(
                            "leproduction: cat={cat} page {page}/{total} fetched={n} added={} skipped={} failed={}",
                            saved.added,
                            saved.skipped,
                            saved.failed
                        );
                        res.add(saved);
                    }
                    None => res.failed += n,
                }
            }
        }
        tracing::info!(
            "leproduction: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        res
    }

    /// `detectLastPage`: самый большой номер `/page/N/` на первой странице
    /// раздела (`Atoi`: переполнение — MaxInt64), не меньше 1.
    async fn detect_last_page(&self, host: &str, cat: &str) -> i64 {
        match self.http_get(&format!("{host}/{cat}/")).await {
            Some(body) if !body.is_empty() => PAGE_NUM
                .captures_iter(&body)
                .map(|c| atoi(&c[1]))
                .fold(1, i64::max),
            _ => 1,
        }
    }

    /// `parsePage`: записи всех страниц раздач со страницы списка. `None` —
    /// список не пришёл; страница раздачи, которая не пришла или пуста,
    /// пропускается.
    async fn parse_page(&self, page_url: &str, host: &str, kind: &str) -> Option<Vec<Torrent>> {
        let body = self.http_get(page_url).await?;
        let posts = extract_post_urls(&body, host);
        let now = GoTime::now();
        let mut out = Vec::new();
        for post in posts {
            let Some(html) = self.http_get(&post).await.filter(|b| !b.is_empty()) else {
                continue;
            };
            out.extend(post_records(&html, &post, kind, now));
        }
        Some(out)
    }

    /// `saveTorrents`: magnet нужен новой записи, при смене названия или если
    /// его нет в базе; если на странице его не было — со страницы
    /// `index.php?do=download&id=N`, не вышло — `failed` (без журнала).
    /// `None` — бакет не прочитался, и бакеты этой страницы не пишутся.
    async fn save(&self, items: Vec<Torrent>, host: &str) -> Option<Saved> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.leproduction.log,
        );
        let mut n = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        for mut incoming in items {
            let key = name_to_hash(
                &as_string(incoming.get("name")),
                &as_string(incoming.get("originalname")),
            );
            if key == ":" || key.trim().is_empty() {
                n.skipped += 1;
                continue;
            }
            if !buckets.contains_key(&key) {
                let db = self.ctx.db.clone();
                let k = key.clone();
                let b = tokio::task::spawn_blocking(move || db.open_draft(&k))
                    .await
                    .ok()?
                    .ok()?;
                buckets.insert(key.clone(), b);
            }
            let url = as_string(incoming.get("url")).into_owned();
            if url.is_empty() {
                n.skipped += 1;
                continue;
            }
            let bucket = buckets.get_mut(&key).expect("bucket");
            // Качество входит в адрес. Записано с чужим (как у Go, см.
            // `own_block`) — запись переезжает, а не раздваивается.
            if !bucket.contains_key(&url)
                && let Some(moved) = old_url(bucket, &url)
                && let Some(t) = bucket.remove(&moved)
            {
                bucket.insert(url.clone(), t);
            }
            let exists = bucket.contains_key(&url);
            let existing = bucket.get(&url).cloned().flatten();
            let old = |k: &str| {
                existing
                    .as_ref()
                    .map(|t| as_string(t.get(k)).into_owned())
                    .unwrap_or_default()
            };
            let title = as_string(incoming.get("title")).into_owned();
            let need_magnet = !exists || old("title") != title || old("magnet").trim().is_empty();
            let tid = as_string(incoming.get("_tid")).into_owned();
            if need_magnet && as_string(incoming.get("magnet")).trim().is_empty() && !tid.is_empty()
            {
                let link = format!("{host}/index.php?do=download&id={tid}");
                if let Some(page) = self.http_get(&link).await.filter(|b| !b.is_empty())
                    && let Some(magnet) = find_magnet(&page)
                {
                    incoming.insert("magnet".into(), Value::from(magnet));
                }
            }
            incoming.remove("_tid");
            if need_magnet && as_string(incoming.get("magnet")).trim().is_empty() {
                n.failed += 1;
                continue;
            }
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
            bucket.insert(url.clone(), r.torrent);
            changed.insert(key, GoTime::now());
            if r.is_new {
                plog.added(&url, &title);
                n.added += 1;
            } else {
                plog.updated(&url, &title);
                n.updated += 1;
            }
        }
        let db = self.ctx.db.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for (key, when) in changed {
                if let Some(b) = buckets.remove(&key) {
                    db.save_draft(&key, b, when);
                }
            }
        })
        .await;
        Some(n)
    }

    /// `httpGet`: тело байтами как UTF-8 при любом коде ответа; `None` —
    /// ошибка запроса.
    async fn http_get(&self, url: &str) -> Option<String> {
        let res = self.ctx.fetcher.get(url, &self.settings()).await.ok()?;
        Some(go_lossy_utf8(&res.body).into_owned())
    }
}

/// `extractPostURLs`: ссылки картинок карточек, затем заголовков `<h3>`, без
/// повторов; путь — от хоста.
pub fn extract_post_urls(body: &str, host: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for re in [&*SHORT_IMG, &*H3_LINK] {
        for m in re.captures_iter(body) {
            let mut u = m[1].to_string();
            if u.starts_with('/') {
                u = format!("{host}{u}");
            }
            if seen.insert(u.clone()) {
                out.push(u);
            }
        }
    }
    out
}

/// Записи страницы раздачи (разбор `parsePage`): по одной на номер
/// торрента. Пусто — нет имени или номеров.
pub fn post_records(html: &str, post_url: &str, kind: &str, now: GoTime) -> Vec<Torrent> {
    let mut name_ru = extract_match(&NAME_RU, html);
    let name_en = extract_match(&NAME_EN, html);
    if name_ru.is_empty() {
        let h1 = extract_match(&H1, html);
        if !h1.is_empty() {
            name_ru = TITLE_TAIL.replace_all(&h1, "").trim().to_string();
        }
    }
    if name_ru.is_empty() {
        return Vec::new();
    }
    let relased = YEAR.captures(html).map_or(0, |m| atoi(&m[1]));
    let decoded = html_unescape(html);
    let mut ids = unique_matches(&DOWNLOAD_ID, &decoded);
    if ids.is_empty() {
        ids = unique_matches(&DOWNLOAD_ID, html);
    }
    if ids.is_empty() {
        ids = unique_matches(&TORRENT_INFO, html);
    }
    if ids.is_empty() {
        return Vec::new();
    }
    let page_magnets: Vec<String> = MAGNET_HREF
        .captures_iter(html)
        .map(|m| html_unescape(&m[1]))
        .collect();
    let stamp = gotime::format_rfc3339_nano(now);
    let orig = first_non_empty(&[&name_en, &name_ru]).to_string();
    let mut out = Vec::with_capacity(ids.len());
    for (i, tid) in ids.iter().enumerate() {
        let around = match own_block(&decoded, tid) {
            Some(block) => block.to_string(),
            None => {
                let needle = format!("torrent_{tid}_info");
                let mut around = take_around(&decoded, &needle, AROUND);
                if around.is_empty() {
                    around = take_around(html, &needle, AROUND);
                }
                around
            }
        };
        let sid = SID_LE.captures(&around).map_or(0, |m| atoi(&m[1]));
        let pir = PIR_LE.captures(&around).map_or(0, |m| atoi(&m[1]));
        let (mut size_name, mut size) = (String::new(), 0);
        if let Some(m) = SIZE_LE.captures(&around) {
            let num = m[1].replace(',', ".");
            size_name = format!("{num} {}", &m[2]);
            let mut v: f64 = num.parse().unwrap_or(0.0);
            match gostr::to_lower(&m[2]).as_str() {
                "tb" => v *= 1024.0 * 1024.0,
                "gb" => v *= 1024.0,
                _ => {}
            }
            size = go_float_to_int(v * 1_048_576.0);
        }
        let (mut quality, mut episodes) = (String::new(), String::new());
        let file = extract_match(&FILE_NAME, &around);
        if !file.is_empty() {
            if let Some(m) = QUALITY.captures(&file) {
                quality = m[1].to_string();
            }
            if let Some(m) = EPISODE.captures(&file) {
                episodes = m[1].to_string();
            }
        }
        let q_digits = if quality.is_empty() {
            "0".to_string()
        } else {
            gostr::to_lower(&quality.replace('p', ""))
        };
        let mut magnet = find_magnet(&around).unwrap_or_default();
        if magnet.is_empty() && i < page_magnets.len() && page_magnets.len() == ids.len() {
            magnet.clone_from(&page_magnets[i]);
        }
        let mut title = name_ru.clone();
        if !name_en.is_empty() {
            title = format!("{name_ru} / {name_en}");
        }
        if !episodes.is_empty() {
            title += &format!(" [{episodes}]");
        }
        if relased > 0 {
            title += &format!(" {relased}");
        }
        if !quality.is_empty() {
            title += &format!(" [{quality}]");
        }
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: vec![kind.to_string()],
                url: format!("{post_url}?q={q_digits}&id={tid}"),
                title,
                sid,
                pir,
                size_name,
                size,
                create_time: stamp.clone(),
                update_time: stamp.clone(),
                name: name_ru.clone(),
                original_name: orig.clone(),
                relased,
                magnet,
                search_name: search_name(&name_ru),
                search_orig: search_name(&orig),
                tid: tid.clone(),
                ..TorrentRecord::default()
            }
            .to_map(),
        );
    }
    out
}

/// Блок торрента на странице, где их несколько, — от его начала до начала
/// следующего, но не дальше [`AROUND`]. Осознанное отличие от Go: у него окно в 20 000 байт в обе
/// стороны, и все торренты страницы получают magnet, размер, качество и сиды
/// первого.
fn own_block<'a>(text: &'a str, tid: &str) -> Option<&'a str> {
    let blocks: Vec<_> = TORRENT_INFO
        .captures_iter(text)
        .map(|m| {
            (
                m.get(0).expect("match").start(),
                m.get(1).expect("id").as_str(),
            )
        })
        .collect();
    let (start, _) = *blocks.iter().find(|(_, id)| *id == tid)?;
    let next = blocks.iter().find(|(at, id)| *at > start && *id != tid);
    if next.is_none() && blocks.iter().all(|(_, id)| *id == tid) {
        return None;
    }
    let mut end = next.map_or(text.len(), |(at, _)| *at).min(start + AROUND);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(&text[start..end])
}

/// magnet из `href`, иначе первый `magnet:` в тексте; разэкранированный.
fn find_magnet(s: &str) -> Option<String> {
    MAGNET_HREF
        .captures(s)
        .or_else(|| MAGNET_RAW.captures(s))
        .map(|m| html_unescape(&m[1]))
}

/// Адрес, под которым та же раздача записана с другим качеством.
fn old_url(bucket: &Bucket, url: &str) -> Option<String> {
    let parts = |u: &str| {
        let (page, query) = u.split_once("?q=")?;
        let (_, id) = query.split_once("&id=")?;
        Some((page.to_string(), id.to_string()))
    };
    let new = parts(url)?;
    let same = |u: &&String| parts(u).as_ref() == Some(&new);
    bucket.keys().find(same).cloned()
}

/// `extractMatch`: первая группа, разэкранированная и обрезанная.
fn extract_match(re: &Regex, s: &str) -> String {
    re.captures(s)
        .map_or_else(String::new, |m| html_unescape(&m[1]).trim().to_string())
}

/// `uniqueMatches`: первые группы без повторов, по порядку.
fn unique_matches(re: &Regex, s: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    re.captures_iter(s)
        .map(|m| m[1].to_string())
        .filter(|v| seen.insert(v.clone()))
        .collect()
}

/// `takeAround`: `radius` байт по обе стороны от `needle`. Место ищется в
/// тексте, переведённом в нижний регистр (`strings.ToLower`), а вырезается
/// из исходного: если перевод меняет длину знаков, окно сдвигается, как у
/// Go. Край окна может разрезать знак — его байты становятся U+FFFD.
pub fn take_around(text: &str, needle: &str, radius: usize) -> String {
    let lower = gostr::to_lower(text);
    let Some(idx) = lower.find(&gostr::to_lower(needle)) else {
        return String::new();
    };
    let end = (idx + needle.len() + radius).min(text.len());
    let start = idx.saturating_sub(radius).min(end);
    go_lossy_utf8(&text.as_bytes()[start..end]).into_owned()
}

/// `strconv.Atoi` по строке из цифр: переполнение — MaxInt64.
fn atoi(digits: &str) -> i64 {
    digits.parse().unwrap_or(i64::MAX)
}

#[cfg(test)]
#[path = "leproduction_tests.rs"]
mod tests;
