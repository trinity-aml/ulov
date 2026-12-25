//! anidub: каталог DLE (tr.anidub.com) без входа. Порт `cron/anidub` из
//! jacred-go.
//!
//! Одна операция — `parse` со страницами `parseFrom`–`parseTo`. Каталог
//! (`<host>` и `<host>/page/N/`) режется на карточки по `<article` (или по
//! `<div class="story`, `<div class="rand`, `<li><a href="`, если `<article`
//! нет). У каждой карточки каждый прогон качается страница раздачи: год,
//! magnet и размер; без magnet — `.torrent` по ссылке `engine/download.php`.
//! Тело читается как есть, байтами UTF-8 (`string(res.Body)` у Go).

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{Value, json};
use ulov_config::TrackerSettings;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, gostr, merge_torrent, name_to_hash, search_name};

use crate::gojson::{float_value, go_lossy_utf8};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, html_unescape};
use crate::torrent::torrent_to_magnet;
use crate::{CronError, Ctx, ParseResult, ParserLog, Reply, RunFlag, Saved};

const TRACKER: &str = "anidub";

macro_rules! go_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

go_re!(CLEAN_SPACE, r"[\n\r\t\x{00A0} ]+");
go_re!(DATE_LINE, r"(?is)<li><b>Дата:</b>\s*([^<]+)</li>");
go_re!(LINK, r#"(?is)<a href="([^"]+)"[^>]*>([^<]+)</a>"#);
go_re!(NAME_PAIR, r"^([^/]+)\s*/\s*([^\[]+?)(?:\s*\[|$)");
go_re!(SIMPLE_NAME, r"^([^\[]+?)(?:\s*\[|$)");
go_re!(
    YEAR_LINK,
    r"(?is)<b>Год:\s*</b>\s*<span>\s*<a[^>]*>([0-9]{4})</a>\s*</span>"
);
go_re!(YEAR_SPAN, r"(?is)<b>Год:\s*</b>\s*<span>([0-9]{4})</span>");
go_re!(MAGNET, r#"(?is)href="(magnet:\?[^"]+)""#);
go_re!(
    DOWNLOAD,
    r#"(?is)href="([^"]*engine/download\.php\?id=[0-9]+)""#
);
go_re!(TAB_QUALITY, r#"(?i)<div id="[a-z]*(2160|1080|720)p?""#);
go_re!(SIZE_SPAN, r"(?is)Размер[^:]*:\s*<span[^>]*>([^<]+)</span>");
go_re!(SIZE_INLINE, r"(?is)Размер[^:]*:\s*([^<]+)");
go_re!(
    INLINE_SPLIT,
    r#"<div class="story|<div class="rand|<li><a href=""#
);
go_re!(DMY, r"([0-9]{1,2})-([0-9]{2})-([0-9]{4})");
go_re!(FALLBACK_SPLIT, r"(\[|/|\(|\|)");
go_re!(
    SIZE_NUM,
    r"(?i)([0-9]+(?:[\.,][0-9]+)?)\s*(TB|GB|MB|KB|ТБ|ГБ|МБ|КБ)"
);

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
}

/// Ответ `/cron/anidub/parse` (`fetched` — это `parsed`).
pub fn reply(res: Result<ParseResult, (ParseResult, CronError)>) -> Reply {
    match res {
        Ok(r) => Reply::ok(json!({
            "status": r.status,
            "parsed": r.fetched,
            "added": r.added,
            "updated": r.updated,
            "skipped": r.skipped,
            "failed": r.failed,
            "text": format!(
                "parsed={} +{} ~{} ={} failed={}",
                r.fetched, r.added, r.updated, r.skipped, r.failed
            ),
        })),
        Err((r, e)) => Reply::error(&e, &r.status),
    }
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            busy: AtomicBool::new(false),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.anidub.clone()
    }

    fn host(&self) -> String {
        self.settings()
            .host
            .trim()
            .trim_end_matches('/')
            .to_string()
    }

    /// `Parse`: страницы с `from` по `to`. Без `from` — с первой, без `to` —
    /// одна; обратный порядок меняется. `parseDelay` — перед каждой страницей,
    /// кроме первой. Ошибка запроса страницы или записи — конец обхода, и
    /// счётчики этой страницы теряются.
    pub async fn parse(&self, from: i64, to: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        let host = self.host();
        if host.is_empty() {
            return Ok(ParseResult::with_status("conf"));
        }
        let mut start = if from > 0 { from } else { 1 };
        let mut end = if to > 0 { to } else { start };
        if start > end {
            std::mem::swap(&mut start, &mut end);
        }
        let mut res = ParseResult::with_status("ok");
        for page in start..=end {
            if page > start {
                self.ctx.delay(self.settings().parse_delay).await;
            }
            match self.parse_page(&host, page).await {
                Ok((parsed, saved)) => {
                    res.fetched += parsed;
                    res.add(saved);
                }
                Err(e) => return Err((res, e)),
            }
        }
        tracing::info!(
            "anidub: done parsed={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `parsePage`: страница 1 — сам хост, остальные — `/page/N/`. Ответ не
    /// 2xx, пустое тело и тело без `dle-content` — пустая страница.
    async fn parse_page(&self, host: &str, page: i64) -> Result<(usize, Saved), CronError> {
        let url = if page > 1 {
            format!("{host}/page/{page}/")
        } else {
            host.to_string()
        };
        let body = self.fetch_text(&url).await?;
        if body.is_empty() || !body.contains("dle-content") {
            return Ok((0, Saved::default()));
        }
        let items = parse_page_html(host, &body, page, GoTime::now());
        if items.is_empty() {
            return Ok((0, Saved::default()));
        }
        let parsed = items.len();
        let saved = self.save(host, items).await?;
        Ok((parsed, saved))
    }

    /// `saveTorrents`. Страница раздачи качается у каждой карточки; ошибка
    /// запроса — `failed` без записи в журнал. Новая раздача без magnet —
    /// `failed`, известная сливается и без него. Ошибка чтения бакета —
    /// ошибка обхода, и бакеты этой страницы не записываются.
    async fn save(&self, host: &str, items: Vec<Torrent>) -> Result<Saved, CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.anidub.log,
        );
        let mut n = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        for mut incoming in items {
            let key = name_to_hash(
                &as_string(incoming.get("name")),
                &as_string(incoming.get("originalname")),
            );
            if key.trim().is_empty() || key == ":" {
                n.skipped += 1;
                continue;
            }
            if !buckets.contains_key(&key) {
                let db = self.ctx.db.clone();
                let k = key.clone();
                let b = tokio::task::spawn_blocking(move || db.open_draft(&k))
                    .await
                    .map_err(|e| CronError::new(e.to_string()))?
                    .map_err(|e| CronError::new(e.to_string()))?;
                buckets.insert(key.clone(), b);
            }
            let url = as_string(incoming.get("url")).trim().to_string();
            if url.is_empty() {
                n.skipped += 1;
                continue;
            }
            let exists = buckets[&key].contains_key(&url);
            let Ok(detail) = self.fetch_text(&url).await else {
                n.failed += 1;
                continue;
            };
            if !detail.is_empty() {
                let released = extract_released(&detail);
                if released > 0 {
                    incoming.insert("relased".into(), Value::from(released));
                }
                let magnet = match_one(&MAGNET, &detail);
                if !magnet.is_empty() {
                    incoming.insert("magnet".into(), Value::from(magnet));
                }
                let size = extract_size_name(&detail);
                if !size.is_empty() {
                    incoming.insert("size".into(), float_value(parse_size_bytes(&size)));
                    incoming.insert("sizeName".into(), Value::from(size));
                }
            }
            if as_string(incoming.get("magnet")).trim().is_empty() && !detail.is_empty() {
                let link = build_download_url(host, &match_one(&DOWNLOAD, &detail));
                if !link.is_empty()
                    && let Some(data) = self.download(&link).await
                    && !data.is_empty()
                    && let Ok(magnet) = torrent_to_magnet(&data)
                    && !magnet.is_empty()
                {
                    incoming.insert("magnet".into(), Value::from(magnet));
                }
            }
            let mut title = as_string(incoming.get("title")).into_owned();
            if let Some(tagged) = with_quality(
                &title,
                &detail,
                buckets[&key].get(&url).and_then(Option::as_deref),
            ) {
                incoming.insert("title".into(), Value::from(tagged.clone()));
                title = tagged;
            }
            if as_string(incoming.get("magnet")).trim().is_empty() && !exists {
                plog.failed(&url, &title);
                n.failed += 1;
                continue;
            }
            let bucket = buckets.get_mut(&key).expect("bucket");
            let existing = bucket.get(&url).cloned().flatten();
            let had_record = existing.is_some();
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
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
            if r.is_new {
                plog.added(&url, &title);
                n.added += 1;
            } else {
                plog.updated(&url, &title);
                n.updated += 1;
            }
        }
        let db = self.ctx.db.clone();
        tokio::task::spawn_blocking(move || {
            for (key, when) in changed {
                if let Some(b) = buckets.remove(&key) {
                    db.save_draft(&key, b, when);
                }
            }
        })
        .await
        .map_err(|e| CronError::new(e.to_string()))?;
        Ok(n)
    }

    /// `fetchText`: ошибка запроса — ошибка, ответ не 2xx — пустое тело.
    async fn fetch_text(&self, url: &str) -> Result<String, CronError> {
        let res = self
            .ctx
            .fetcher
            .get(url, &self.settings())
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Ok(String::new());
        }
        Ok(go_lossy_utf8(&res.body).into_owned())
    }

    /// `download`: ошибка запроса и ответ не 2xx — `None`.
    async fn download(&self, url: &str) -> Option<Vec<u8>> {
        let res = self.ctx.fetcher.get(url, &self.settings()).await.ok()?;
        (200..300).contains(&res.status).then_some(res.body)
    }
}

/// `parsePageHTML`: карточки страницы каталога. Вся страница сначала
/// разэкранируется (название — ещё раз), NBSP — пробел.
pub fn parse_page_html(host: &str, body: &str, page: i64, now: GoTime) -> Vec<Torrent> {
    let decoded = html_unescape(body)
        .replace('\u{a0}', " ")
        .replace("&nbsp;", " ");
    let rows: Vec<&str> = if decoded.contains("<article") {
        decoded.split("<article").collect()
    } else {
        INLINE_SPLIT.split(&decoded).collect()
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows.into_iter().skip(1) {
        if row.trim().is_empty() || !row.contains("href=\"") || !row.contains(".html") {
            continue;
        }
        let create_time = parse_create_time(&match_one(&DATE_LINE, row), page, now);
        if create_time.is_zero() {
            continue;
        }
        let Some(m) = LINK.captures(row) else {
            continue;
        };
        let path = m[1].trim();
        let title = clean_text(&m[2]);
        if path.is_empty() || title.is_empty() {
            continue;
        }
        if path.contains("/user/")
            || path.contains("/xfsearch/")
            || path.contains("/forum/")
            || path.contains("javascript:")
            || path.starts_with('#')
            || !path.contains(".html")
        {
            continue;
        }
        let url = if gostr::to_lower(path).starts_with("http") {
            path.to_string()
        } else {
            format!("{host}/{}", path.trim_start_matches('/'))
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let (mut name, mut original) = parse_names(&title);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        if name.trim().is_empty() {
            continue;
        }
        if original.trim().is_empty() {
            original.clone_from(&name);
        }
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: determine_types(path),
                url,
                sid: 1,
                create_time: gotime::format_rfc3339_nano(create_time),
                update_time: gotime::format_rfc3339_nano(now),
                search_name: search_name(&name),
                search_orig: search_name(first_non_empty(&[&original, &name])),
                title,
                name,
                original_name: original,
                ..TorrentRecord::default()
            }
            .to_map(),
        );
    }
    out
}

/// `parseCreateTime`: «Сегодня» — сейчас, «Вчера» — ровно сутки назад,
/// `Д-ММ-ГГГГ` — полночь UTC (неверная дата — нулевое время, и карточка
/// пропускается). Без даты — сейчас на первой странице, иначе нулевое время.
pub fn parse_create_time(raw: &str, page: i64, now: GoTime) -> GoTime {
    let raw = clean_text(raw);
    let fallback = if page == 1 { now } else { gotime::ZERO };
    if raw.is_empty() {
        return fallback;
    }
    if raw.contains("Сегодня") {
        return now;
    }
    if raw.contains("Вчера") {
        let ns = now.unix_nanos() - 86_400 * 1_000_000_000;
        return GoTime::from_unix(0, ns as i64);
    }
    let Some(m) = DMY.captures(&raw) else {
        return fallback;
    };
    // time.Parse("02.01.2006"): месяц 1–12, день — в пределах месяца.
    let day: i64 = m[1].parse().unwrap_or(0);
    let month: i64 = m[2].parse().unwrap_or(0);
    let year: i64 = m[3].parse().unwrap_or(0);
    if !(1..=12).contains(&month) || day < 1 || day > gotime::month_days(year, month) {
        return gotime::ZERO;
    }
    gotime::utc_midnight(year, month, day)
}

/// `determineTypes` по адресу раздачи.
pub fn determine_types(path: &str) -> Vec<String> {
    let lower = gostr::to_lower(path);
    let types: &[&str] = if lower.contains("/dorama/") {
        &["dorama"]
    } else if lower.contains("/anime_movie/") || lower.contains("/anime-movie/") {
        &["anime", "movie"]
    } else if lower.contains("/anime_ova/") || lower.contains("/anime-ova/") {
        &["anime", "ova"]
    } else if lower.contains("/anime_tv/") || lower.contains("/anime-tv/") {
        &["anime", "serial"]
    } else {
        &["anime"]
    };
    types.iter().map(|t| (*t).to_string()).collect()
}

/// `parseNames`: «имя / оригинал [...]», иначе «имя [...]».
pub fn parse_names(title: &str) -> (String, String) {
    if let Some(m) = NAME_PAIR.captures(title) {
        return (clean_text(&m[1]), clean_text(&m[2]));
    }
    if let Some(m) = SIMPLE_NAME.captures(title) {
        return (clean_text(&m[1]), String::new());
    }
    (String::new(), String::new())
}

/// `fallbackName`: название до первой `[`, `/`, `(` или `|`.
fn fallback_name(title: &str) -> String {
    clean_text(FALLBACK_SPLIT.splitn(title, 2).next().unwrap_or(""))
}

/// `cleanText`: обрезка, разэкранирование, пробелы (и NBSP, табуляция,
/// переводы строк) — одним пробелом.
fn clean_text(s: &str) -> String {
    let s = html_unescape(s.trim());
    CLEAN_SPACE.replace_all(&s, " ").trim().to_string()
}

/// `matchOne`: первая группа через `cleanText`.
fn match_one(re: &Regex, s: &str) -> String {
    re.captures(s)
        .map_or_else(String::new, |m| clean_text(&m[1]))
}

/// `extractReleased`: год из ссылки, затем из `<span>`; годен только
/// 1901 — следующий год.
/// Название с качеством — « [1080p]» в конце. Отличие от Go: качество написано
/// только на вкладке страницы раздачи (`id="tv1080"`), и у Go все раздачи — 480.
/// Берётся вкладка, на которой стоит первая ссылка на торрент: его он и качает.
/// Вкладки не видно (страница не открылась) — остаётся метка, которая была.
fn with_quality(title: &str, detail: &str, old: Option<&Torrent>) -> Option<String> {
    if ["2160p", "1080p", "720p"].iter().any(|q| title.contains(q)) {
        return None;
    }
    let tabs = DOWNLOAD.find(detail).map_or("", |m| &detail[..m.start()]);
    if let Some(tab) = TAB_QUALITY.captures_iter(tabs).last() {
        return Some(format!("{title} [{}p]", &tab[1]));
    }
    let old = as_string(old?.get("title")).into_owned();
    let tag = old.strip_prefix(title)?;
    [" [2160p]", " [1080p]", " [720p]"]
        .contains(&tag)
        .then_some(old)
}

fn extract_released(body: &str) -> i64 {
    let max = gotime::utc_date(GoTime::now()).0 + 1;
    for re in [&*YEAR_LINK, &*YEAR_SPAN] {
        if let Some(m) = re.captures(body) {
            let y: i64 = m[1].trim().parse().unwrap_or(0);
            if y > 1900 && y <= max {
                return y;
            }
        }
    }
    0
}

/// `extractSizeName`: размер в `<span>` после «Размер…:», иначе текст после
/// двоеточия.
fn extract_size_name(body: &str) -> String {
    let s = clean_text(&match_one(&SIZE_SPAN, body));
    if !s.is_empty() {
        return s;
    }
    clean_text(&match_one(&SIZE_INLINE, body))
}

/// `buildDownloadURL`: ссылка с `http` в начале (любым регистром) — как
/// есть, иначе от хоста.
fn build_download_url(host: &str, raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if gostr::to_lower(raw).starts_with("http") {
        return raw.to_string();
    }
    format!(
        "{}/{}",
        host.trim_end_matches('/'),
        raw.trim_start_matches('/')
    )
}

/// `parseSizeBytes`: число (с `.` или `,`) и единица KB–TB латиницей или
/// кириллицей, в любом регистре; float64, как у Go.
pub fn parse_size_bytes(v: &str) -> f64 {
    let Some(m) = SIZE_NUM.captures(v.trim()) else {
        return 0.0;
    };
    let n: f64 = m[1].replace(',', ".").parse().unwrap_or(0.0);
    match gostr::to_upper(&m[2]).as_str() {
        "TB" | "ТБ" => n * 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "GB" | "ГБ" => n * 1024.0 * 1024.0 * 1024.0,
        "MB" | "МБ" => n * 1024.0 * 1024.0,
        "KB" | "КБ" => n * 1024.0,
        _ => 0.0,
    }
}

/// `fileTime`: `updateTime`, затем `createTime` записи (RFC 3339); иначе
/// нулевое время.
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
    gotime::ZERO
}

#[cfg(test)]
#[path = "anidub_tests.rs"]
mod tests;
