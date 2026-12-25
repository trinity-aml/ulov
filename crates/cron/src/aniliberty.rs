//! aniliberty (бывшая Anilibria): JSON API `/api/v1/anime/torrents`. Порт
//! `cron/aniliberty` из jacred-go.
//!
//! Одна операция — `parse` со страницами `parseFrom`–`parseTo` (по 50 раздач).
//! magnet и размер — в самом ответе, `.torrent` не качается. Ответ читается
//! с семантикой `encoding/json` ([`crate::gojson`]); не JSON, неверный тип
//! любого поля или пустой `data` — страница пропускается без ошибки.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::json;
use ulov_config::TrackerSettings;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, gostr, merge_torrent, name_to_hash, search_name};

use crate::gojson::{self, go_decode_struct};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::{CronError, Ctx, ParseResult, ParserLog, Reply, RunFlag, Saved};

const TRACKER: &str = "aniliberty";

static QUALITY_INFO: LazyLock<Regex> = LazyLock::new(|| re(r"(\[[^\]]+\](?:\s*\[[^\]]+\])*)\s*$"));
static QUALITY_NUM: LazyLock<Regex> = LazyLock::new(|| re(r"(\d{3,4})p?"));

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
}

/// Итог `parse`: счётчики (`fetched` — это `parsed`) и `lastPage` из `meta`.
#[derive(Debug, Default)]
pub struct Outcome {
    pub res: ParseResult,
    pub last_page: i64,
}

impl Outcome {
    fn status(status: &str) -> Outcome {
        Outcome {
            res: ParseResult::with_status(status),
            last_page: 0,
        }
    }
}

/// Ответ `/cron/aniliberty/parse`.
pub fn reply(res: Result<Outcome, (ParseResult, CronError)>) -> Reply {
    match res {
        Ok(Outcome { res: r, last_page }) => Reply::ok(json!({
            "status": r.status,
            "parsed": r.fetched,
            "added": r.added,
            "updated": r.updated,
            "skipped": r.skipped,
            "failed": r.failed,
            "lastPage": last_page,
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
        self.ctx.config().trackers.aniliberty.clone()
    }

    /// `Parse`: страницы с `from` по `to` (не больше `last_page` из ответа).
    /// Без `from` — с первой, без `to` — одна; обратный порядок меняется.
    pub async fn parse(&self, from: i64, to: i64) -> Result<Outcome, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(Outcome::status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(Outcome::status("disabled"));
        }
        let host = self
            .settings()
            .host
            .trim()
            .trim_end_matches('/')
            .to_string();
        if host.is_empty() {
            return Ok(Outcome::status("conf"));
        }
        let mut start = if from > 0 { from } else { 1 };
        let mut end = if to > 0 { to } else { start };
        if start > end {
            std::mem::swap(&mut start, &mut end);
        }
        let mut out = Outcome::status("ok");
        let mut last_page = i64::MAX;
        let mut page = start;
        while page <= end && page <= last_page {
            if page > start {
                self.ctx.delay(self.settings().parse_delay).await;
            }
            let (parsed, saved, lp) = match self.parse_page(&host, page).await {
                Ok(v) => v,
                Err(e) => return Err((out.res, e)),
            };
            out.res.fetched += parsed;
            out.res.add(saved);
            if lp > 0 {
                last_page = lp;
                out.last_page = lp;
            }
            if page >= last_page {
                break;
            }
            page += 1;
        }
        let r = &out.res;
        tracing::info!(
            "aniliberty: done parsed={} added={} skipped={} failed={}",
            r.fetched,
            r.added,
            r.skipped,
            r.failed
        );
        Ok(out)
    }

    /// `parsePage`: раздачи страницы, их запись и `last_page`. Ошибка — только
    /// запрос (не 2xx тоже) и запись в базу.
    async fn parse_page(&self, host: &str, page: i64) -> Result<(usize, Saved, i64), CronError> {
        let url = format!("{host}/api/v1/anime/torrents?page={page}&limit=50");
        let res = self
            .ctx
            .fetcher
            .get(&url, &self.settings())
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Err(CronError::new(format!("http status {}", res.status)));
        }
        let Ok(resp) = gojson::unmarshal::<ApiResponse>(&res.body) else {
            return Ok((0, Saved::default(), 0));
        };
        if resp.data.is_empty() {
            return Ok((0, Saved::default(), 0));
        }
        let now = GoTime::now();
        let mut items = Vec::with_capacity(resp.data.len());
        let mut failed = 0;
        for it in &resp.data {
            match convert_torrent(host, it, now) {
                Some(t) => items.push(t),
                None => failed += 1,
            }
        }
        let parsed = items.len();
        let mut saved = self.save(items).await?;
        saved.failed += failed;
        let lp = resp.meta.map_or(0, |m| m.pages());
        Ok((parsed, saved, lp))
    }

    /// `saveTorrents`: каждая раздача — в бакет по имени и оригиналу через
    /// `MergeTorrent`. Время файла бакета — `updateTime` (или `createTime`)
    /// последней изменённой записи.
    async fn save(&self, items: Vec<Torrent>) -> Result<Saved, CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.aniliberty.log,
        );
        let db = self.ctx.db.clone();
        let tracks_attempt = cfg.tracks_attempt;
        tokio::task::spawn_blocking(move || {
            let mut n = Saved::default();
            let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
            let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
            for incoming in items {
                let key = name_to_hash(
                    &as_string(incoming.get("name")),
                    &as_string(incoming.get("originalname")),
                );
                if key.trim().is_empty() || key == ":" {
                    n.skipped += 1;
                    continue;
                }
                if !buckets.contains_key(&key) {
                    let b = db
                        .open_draft(&key)
                        .map_err(|e| CronError::new(e.to_string()))?;
                    buckets.insert(key.clone(), b);
                }
                let url = as_string(incoming.get("url")).into_owned();
                if url.trim().is_empty() {
                    n.skipped += 1;
                    continue;
                }
                let bucket = buckets.get_mut(&key).expect("bucket");
                let existing = bucket.get(&url).cloned().flatten();
                let had_record = existing.is_some();
                let r = merge_torrent(existing, &incoming, tracks_attempt);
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
            for (key, when) in changed {
                if let Some(b) = buckets.remove(&key) {
                    db.save_draft(&key, b, when);
                }
            }
            Ok(n)
        })
        .await
        .map_err(|e| CronError::new(e.to_string()))?
    }
}

/// `convertTorrent`: раздача API — запись базы. Нет magnet, релиза или обоих
/// имён — `None` (строка `failed`).
pub fn convert_torrent(host: &str, it: &ApiTorrent, now: GoTime) -> Option<Torrent> {
    let release = it.release.as_ref()?;
    if it.magnet.trim().is_empty() {
        return None;
    }
    let names = release.name.as_ref();
    let mut name = names.map_or("", |n| n.main.trim()).to_string();
    let mut original = names.map_or("", |n| n.english.trim()).to_string();
    if name.is_empty() && original.is_empty() {
        return None;
    }
    let mut title = build_base_title(&name, &original);
    if let Some(year) = release.year
        && year > 0
    {
        title += &format!(" / {year}");
    }
    let qi = extract_quality_info(&it.label);
    if !qi.is_empty() {
        title += " / ";
        title += &qi;
    }
    let create_time = parse_api_time(&it.created_at, now);
    let mut update_time = parse_api_time(&it.updated_at, now);
    if update_time.is_zero() {
        update_time = create_time;
    }
    let hash = it.hash.trim();
    let alias = release.alias.trim();
    let mut url = if alias.is_empty() {
        format!("{host}/api/v1/anime/torrents/{hash}")
    } else {
        format!(
            "{host}/anime/releases/release/{}",
            alias.trim_start_matches('/')
        )
    };
    if !hash.is_empty() {
        url += "?hash=";
        url += hash;
    }
    if name.is_empty() {
        name.clone_from(&original);
    }
    if original.is_empty() {
        original.clone_from(&name);
    }
    let video_type = it
        .kind
        .as_ref()
        .map(|v| gostr::to_lower(v.value.trim()))
        .unwrap_or_default();
    let release_type = release.kind.as_ref().map_or("", |v| v.value.as_str());
    Some(
        TorrentRecord {
            tracker_name: TRACKER.into(),
            types: determine_types(release_type),
            url,
            title,
            sid: it.seeders,
            pir: it.leechers,
            create_time: gotime::format_rfc3339_nano(create_time),
            update_time: gotime::format_rfc3339_nano(update_time),
            search_name: search_name(&name),
            search_orig: search_name(&original),
            relased: release.year.unwrap_or(0),
            magnet: it.magnet.trim().to_string(),
            size_name: format_size(it.size),
            quality: parse_quality(it.quality.as_ref().map_or("", |v| v.value.as_str())),
            video_type,
            name,
            original_name: original,
            ..TorrentRecord::default()
        }
        .to_map(),
    )
}

/// `buildBaseTitle`: «имя / оригинал», одно из них, если они совпадают без
/// учёта регистра или второго нет.
pub fn build_base_title(name: &str, original: &str) -> String {
    let (name, original) = (name.trim(), original.trim());
    if !name.is_empty() && !original.is_empty() && !gostr::equal_fold(name, original) {
        return format!("{name} / {original}");
    }
    if !name.is_empty() {
        return name.to_string();
    }
    if !original.is_empty() {
        return original.to_string();
    }
    "Unknown".into()
}

/// `extractQualityInfo`: скобки `[…]` в конце метки («[1080p] [HEVC]»).
pub fn extract_quality_info(label: &str) -> String {
    QUALITY_INFO
        .captures(label.trim())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_default()
}

/// `determineTypes` по типу релиза.
pub fn determine_types(kind: &str) -> Vec<String> {
    let types: &[&str] = match gostr::to_upper(kind.trim()).as_str() {
        "MOVIE" => &["anime", "movie"],
        "OVA" | "OAD" => &["anime", "ova"],
        "SPECIAL" => &["anime", "special"],
        "ONA" | "WEB" => &["anime", "ona"],
        "DORAMA" => &["dorama"],
        _ => &["anime", "serial"],
    };
    types.iter().map(|t| (*t).to_string()).collect()
}

/// `formatSize`: `%.2f` в Mb, GB или TB.
pub fn format_size(bytes: i64) -> String {
    let b = bytes as f64;
    if bytes < 1_073_741_824 {
        format!("{:.2} Mb", b / 1_048_576.0)
    } else if bytes < 1_099_511_627_776 {
        format!("{:.2} GB", b / 1_073_741_824.0)
    } else {
        format!("{:.2} TB", b / 1_099_511_627_776.0)
    }
}

/// `parseQuality`: 2160 для 4K/UHD, иначе первое число из 3–4 цифр,
/// округлённое вниз до 1080/720/480 (меньше 480 — как есть); нет — 480.
pub fn parse_quality(v: &str) -> i64 {
    let q = gostr::to_lower(v.trim());
    if q.is_empty() {
        return 480;
    }
    if q.contains("4k") || q.contains("2160p") || q.contains("uhd") {
        return 2160;
    }
    if let Some(n) = QUALITY_NUM
        .captures(&q)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
    {
        return match n {
            2160.. => 2160,
            1080.. => 1080,
            720.. => 720,
            480.. => 480,
            _ => n,
        };
    }
    480
}

/// `parseAPITime`: `time.Parse` по макетам RFC3339Nano, RFC3339,
/// `2006-01-02 15:04:05`, `2006-01-02T15:04:05.000000Z` и
/// `2006-01-02T15:04:05.000Z`. Пустая или негодная строка — `now`.
pub fn parse_api_time(v: &str, now: GoTime) -> GoTime {
    let v = v.trim();
    if v.is_empty() {
        return now;
    }
    gotime::parse_rfc3339_strict(v)
        .or_else(|| gotime::parse_space_datetime(v))
        .or_else(|| parse_fixed_fraction_z(v, 6))
        .or_else(|| parse_fixed_fraction_z(v, 3))
        .unwrap_or(now)
}

/// Макет с дробью ровно из `n` знаков и буквой `Z` (`.000000Z`, `.000Z`).
/// Цифры дроби Go читает своим `atoi`, который допускает знак: «.+12345Z»
/// проходит, хотя RFC 3339 его не принимает. Отрицательная дробь — ошибка.
fn parse_fixed_fraction_z(v: &str, n: usize) -> Option<GoTime> {
    let b = v.as_bytes();
    let head = b.len().checked_sub(n + 2)?;
    if !matches!(head, 18 | 19) || !matches!(b[head], b'.' | b',') || b[b.len() - 1] != b'Z' {
        return None;
    }
    let base =
        gotime::parse_rfc3339_strict(&format!("{}Z", std::str::from_utf8(&b[..head]).ok()?))?;
    let chunk = &b[head + 1..head + 1 + n];
    let (neg, digits) = match chunk[0] {
        b'-' => (true, &chunk[1..]),
        b'+' => (false, &chunk[1..]),
        _ => (false, chunk),
    };
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value = digits
        .iter()
        .fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0'));
    if neg && value != 0 {
        return None;
    }
    let nanos = value * 10i64.pow(9 - n as u32);
    // У `base` дроби нет: секунды делятся нацело.
    let secs = base.unix_nanos().div_euclid(1_000_000_000) as i64;
    Some(GoTime::from_unix(secs, nanos))
}

/// `fileTime`: время файла бакета — `updateTime`, затем `createTime` записи
/// (RFC 3339 или `2006-01-02 15:04:05`), иначе сейчас.
fn file_time(t: Option<&Torrent>) -> GoTime {
    if let Some(t) = t {
        for key in ["updateTime", "createTime"] {
            let s = as_string(t.get(key));
            let s = s.trim();
            if s.is_empty() {
                continue;
            }
            if let Some(tm) =
                gotime::parse_rfc3339_strict(s).or_else(|| gotime::parse_space_datetime(s))
            {
                return tm;
            }
        }
    }
    GoTime::now()
}

#[derive(Default)]
pub struct ApiResponse {
    pub data: Vec<ApiTorrent>,
    pub meta: Option<ApiMeta>,
}

#[derive(Default)]
pub struct ApiMeta {
    pub last_page: i64,
    pub pagination: Option<ApiPagination>,
}

#[derive(Default)]
pub struct ApiPagination {
    pub total_pages: i64,
}

impl ApiMeta {
    /// Число страниц. Живой API пишет его в `pagination.total_pages`, поля
    /// `last_page`, которое читает Go, там нет.
    fn pages(&self) -> i64 {
        match &self.pagination {
            Some(p) if self.last_page == 0 => p.total_pages,
            _ => self.last_page,
        }
    }
}

#[derive(Default)]
pub struct ApiTorrent {
    pub id: i64,
    pub hash: String,
    pub magnet: String,
    pub label: String,
    pub size: i64,
    pub seeders: i64,
    pub leechers: i64,
    pub created_at: String,
    pub updated_at: String,
    pub quality: Option<ApiValue>,
    pub kind: Option<ApiValue>,
    pub release: Option<ApiRelease>,
}

#[derive(Default)]
pub struct ApiValue {
    pub value: String,
}

#[derive(Default)]
pub struct ApiRelease {
    pub alias: String,
    pub year: Option<i64>,
    pub kind: Option<ApiValue>,
    pub name: Option<ApiName>,
}

#[derive(Default)]
pub struct ApiName {
    pub main: String,
    pub english: String,
}

go_decode_struct!(ApiResponse, "an aniliberty API response", {
    "data" => data,
    "meta" => meta,
});
go_decode_struct!(ApiMeta, "aniliberty API meta", {
    "last_page" => last_page,
    "pagination" => pagination,
});
go_decode_struct!(ApiPagination, "aniliberty API pagination", { "total_pages" => total_pages });
go_decode_struct!(ApiTorrent, "an aniliberty torrent", {
    "id" => id,
    "hash" => hash,
    "magnet" => magnet,
    "label" => label,
    "size" => size,
    "seeders" => seeders,
    "leechers" => leechers,
    "created_at" => created_at,
    "updated_at" => updated_at,
    "quality" => quality,
    "type" => kind,
    "release" => release,
});
go_decode_struct!(ApiValue, "an aniliberty value", { "value" => value });
go_decode_struct!(ApiRelease, "an aniliberty release", {
    "alias" => alias,
    "year" => year,
    "type" => kind,
    "name" => name,
});
go_decode_struct!(ApiName, "an aniliberty name", {
    "main" => main,
    "english" => english,
});

#[cfg(test)]
#[path = "aniliberty_tests.rs"]
mod tests;
