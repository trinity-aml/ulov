//! anistar: аниме и дорамы, без входа. Порт `cron/anistar` из jacred-go.
//!
//! Одна операция — `parse`: разделы anime, hentai и dorams, страницы с 1 до
//! `limit_page` (или до последней по ссылкам `/page/N/` первой страницы), со
//! списка — страницы раздач. На странице раздачи несколько торрентов (блоки
//! `torrent_<id>_info`), каждый — своя запись `<страница>?e=<серия>&id=<id>`;
//! magnet — из `.torrent` (`/engine/gettorrent.php?id=<id>`). Сайт отдаёт всё
//! в CP1251.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::Value;
use ulov_config::TrackerSettings;
use ulov_fetch::decode_cp1251;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, merge_torrent, name_to_hash, search_name};

use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, html_unescape};
use crate::torrent::torrent_to_magnet;
use crate::{Ctx, ParseResult, ParserLog, RunFlag, Saved};

const TRACKER: &str = "anistar";
/// Разделы и типы их раздач (`catTypes`).
const CATEGORIES: [(&str, &str); 3] = [
    ("anime", "anime"),
    ("hentai", "anime"),
    ("dorams", "serial"),
];
/// Окно после начала блока торрента, в котором ищутся серии, дата, сиды и
/// личи (`startIdx + 4000`): у короткого блока туда попадает и следующий.
const BLOCK_WINDOW: usize = 4000;

macro_rules! go_re {
    ($name:ident, $pattern:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pattern));
    };
}

go_re!(POST_URL_ABS, r#"https?://[^"'>]+/\d{2,}-[^"'>]+?\.html"#);
go_re!(POST_URL_REL, r#"/\d{2,}-[^"'>]+?\.html"#);
go_re!(PAGE_NUM, r"/page/([0-9]+)/");
go_re!(H1, r"(?is)<h1[^>]*>\s*(.*?)\s*</h1>");
go_re!(
    TORRENT_BLOCK,
    r#"(?i)<div id="torrent_(\d+)_info"\s+class="torrent""#
);
go_re!(INFO_D1, r#"(?is)<div class="info_d1">\s*([^<]+?)\s*</div>"#);
go_re!(DATE, r"\b(\d{2})-(\d{2})-(\d{4})\b");
go_re!(
    SID,
    r#"(?i)<div class="li_distribute">\s*([0-9]+)\s*</div>"#
);
go_re!(PIR, r#"(?i)<div class="li_swing">\s*([0-9]+)\s*</div>"#);
go_re!(
    SIZE,
    r"(?i)Размер:\s*</b>\s*([0-9]+(?:[.,][0-9]+)?)\s*(Mb|Gb|Tb)\b"
);
go_re!(RANGE, r"\b(\d{1,4})\s*-\s*(\d{1,4})\b");
go_re!(SINGLE_NUM, r"\b(\d{1,4})\b");
go_re!(CLEAN_SPACE, r"\s+");

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            busy: AtomicBool::new(false),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.anistar.clone()
    }

    /// `Parse`. Ошибки страниц и записи в ответ не попадают: страница
    /// пропускается, а раздачи страницы, бакет которой не прочитался, —
    /// `failed`.
    pub async fn parse(&self, limit_page: i64) -> ParseResult {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return ParseResult::with_status("work");
        };
        let host = self.settings().host.trim_end_matches('/').to_string();
        if host.is_empty() {
            return ParseResult::with_status("config missing");
        }
        let mut res = ParseResult::with_status("ok");
        for (path, kind) in CATEGORIES {
            let last_page = if limit_page > 0 {
                limit_page
            } else {
                self.detect_last_page(&host, path).await
            };
            for page in 1..=last_page {
                let list_url = if page > 1 {
                    format!("{host}/{path}/page/{page}/")
                } else {
                    format!("{host}/{path}/")
                };
                let Some(list) = self.http_get(&list_url).await else {
                    continue;
                };
                let posts = extract_post_urls(&list, &host);
                res.fetched += posts.len();
                for post in posts {
                    let Some(items) = self.parse_detail_page(&post, kind).await else {
                        continue;
                    };
                    if items.is_empty() {
                        continue;
                    }
                    match self.save(items, &host).await {
                        Ok(saved) => res.add(saved),
                        Err(n) => {
                            res.failed += n;
                            continue;
                        }
                    }
                    self.ctx.delay(self.settings().parse_delay).await;
                }
            }
        }
        tracing::info!(
            "anistar: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        res
    }

    /// `detectLastPage`: самый большой номер `/page/N/` на первой странице
    /// раздела, не меньше 1.
    async fn detect_last_page(&self, host: &str, path: &str) -> i64 {
        let Some(list) = self.http_get(&format!("{host}/{path}/")).await else {
            return 1;
        };
        PAGE_NUM
            .captures_iter(&list)
            .filter_map(|c| c[1].parse::<i64>().ok())
            .fold(1, i64::max)
    }

    /// `parseDetailPage`: записи по торрентам страницы раздачи. `None` —
    /// страница не пришла или у неё нет имени.
    async fn parse_detail_page(&self, post_url: &str, kind: &str) -> Option<Vec<Torrent>> {
        let html = self.http_get(post_url).await?;
        Some(detail_records(&html, post_url, kind, GoTime::now()))
    }

    /// `saveTorrents`: записи одной страницы раздачи. magnet качается у
    /// новой записи, при смене названия или если его нет в базе; не вышло —
    /// `failed`. `Err` — бакет не прочитался: все записи страницы `failed`.
    async fn save(&self, torrents: Vec<Torrent>, host: &str) -> Result<Saved, usize> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.anistar.log,
        );
        let total = torrents.len();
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
                let db = self.ctx.db.clone();
                let k = key.clone();
                match tokio::task::spawn_blocking(move || db.open_draft(&k)).await {
                    Ok(Ok(b)) => {
                        buckets.insert(key.clone(), b);
                    }
                    _ => return Err(total),
                }
            }
            let url = as_string(incoming.get("url")).into_owned();
            if url.is_empty() {
                n.skipped += 1;
                continue;
            }
            let bucket = &buckets[&key];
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
            incoming.remove("_tid");
            if need_magnet && !tid.is_empty() {
                let url = format!("{host}/engine/gettorrent.php?id={tid}");
                if let Some(data) = self.http_download(&url).await
                    && !data.is_empty()
                    && let Ok(magnet) = torrent_to_magnet(&data)
                    && !magnet.is_empty()
                {
                    incoming.insert("magnet".into(), Value::from(magnet));
                }
            }
            if need_magnet && as_string(incoming.get("magnet")).trim().is_empty() {
                plog.failed(&url, &title);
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
        Ok(n)
    }

    /// `httpGet`: тело в CP1251. Ошибка запроса, ответ 403 и пустое тело —
    /// `None`; остальные коды не проверяются, их тело разбирается.
    async fn http_get(&self, url: &str) -> Option<String> {
        let res = self.ctx.fetcher.get(url, &self.settings()).await.ok()?;
        if res.status == 403 {
            return None;
        }
        let body = decode_cp1251(&res.body);
        (!body.is_empty()).then_some(body)
    }

    /// `httpDownload`: тело как есть; ошибка запроса и ответ 403 — `None`.
    async fn http_download(&self, url: &str) -> Option<Vec<u8>> {
        let res = self.ctx.fetcher.get(url, &self.settings()).await.ok()?;
        (res.status != 403).then_some(res.body)
    }
}

/// Ответ `/cron/anistar/parse`.
pub fn reply(res: ParseResult) -> crate::Reply {
    ParseResult::reply(Ok(res))
}

/// `extractPostURLs`: сначала абсолютные ссылки на раздачи, затем
/// относительные от хоста, без повторов. Относительный шаблон находит и путь
/// абсолютной ссылки, так что ссылка на другой хост даёт две записи.
pub fn extract_post_urls(list: &str, host: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let abs = POST_URL_ABS.find_iter(list).map(|m| m.as_str().to_string());
    let rel = POST_URL_REL
        .find_iter(list)
        .map(|m| format!("{host}{}", m.as_str()));
    for u in abs.chain(rel) {
        if seen.insert(u.clone()) {
            out.push(u);
        }
    }
    out
}

/// Записи страницы раздачи (разбор `parseDetailPage`). Пусто — у страницы
/// нет имени в `<h1>` или нет торрентов.
pub fn detail_records(html: &str, post_url: &str, kind: &str, now: GoTime) -> Vec<Torrent> {
    let h1 = H1
        .captures(html)
        .map(|c| {
            html_unescape(&CLEAN_SPACE.replace_all(&c[1], " "))
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    let (name, original) = match h1.split_once(" / ") {
        Some((n, o)) => (n.trim().to_string(), o.trim().to_string()),
        None => (h1.clone(), String::new()),
    };
    if name.is_empty() {
        return Vec::new();
    }
    let update_time = gotime::format_rfc3339_nano(now);
    let orig = first_non_empty(&[&original, &name]).to_string();
    let base = if original.is_empty() {
        name.clone()
    } else {
        format!("{name} / {original}")
    };
    let mut out = Vec::new();
    for c in TORRENT_BLOCK.captures_iter(html) {
        let tid = c[1].to_string();
        let start = c.get(0).expect("match").start();
        // Go режет окно по байтам; шаблоны ниже не могут кончаться в
        // обрезанном знаке, поэтому окно кончается на границе знака.
        let mut end = (start + BLOCK_WINDOW).min(html.len());
        while !html.is_char_boundary(end) {
            end -= 1;
        }
        let around = &html[start..end];

        let (mut label, mut ep) = ("Серия 1".to_string(), "1".to_string());
        if let Some(m) = INFO_D1.captures(around) {
            let info = html_unescape(&m[1]).trim().to_string();
            if let Some(r) = RANGE.captures(&info) {
                label = format!("Серии {}-{}", &r[1], &r[2]);
                ep = r[1].to_string();
            } else if let Some(s) = SINGLE_NUM.captures(&info) {
                ep = s[1].to_string();
                label = format!("Серия {ep}");
            }
        }

        let mut create_time = now;
        let mut relased = gotime::utc_date(now).0;
        if let Some(d) = DATE.captures(around) {
            let (day, month, year) = (atoi(&d[1]), atoi(&d[2]), atoi(&d[3]));
            if day > 0 && month > 0 && year > 0 {
                create_time = utc_date(year, month, day);
                relased = year;
            }
        }
        let sid = SID.captures(around).map_or(0, |m| atoi(&m[1]));
        let pir = PIR.captures(around).map_or(0, |m| atoi(&m[1]));

        // Отличие от Go: размер есть на странице, но Go его не читает.
        let size_name = SIZE.captures(around).map_or_else(String::new, |m| {
            format!("{} {}", m[1].replace(',', "."), &m[2])
        });

        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: vec![kind.to_string()],
                url: format!("{post_url}?e={ep}&id={tid}"),
                title: format!("{base} — {label}"),
                sid,
                pir,
                size_name,
                create_time: gotime::format_rfc3339_nano(create_time),
                update_time: update_time.clone(),
                name: name.clone(),
                original_name: orig.clone(),
                relased,
                search_name: search_name(&name),
                search_orig: search_name(&orig),
                tid,
                ..TorrentRecord::default()
            }
            .to_map(),
        );
    }
    out
}

/// `strconv.Atoi` над цифрами: переполнение — MaxInt64, как отдаёт Go
/// вместе с ошибкой, которую парсер не смотрит.
pub fn atoi(digits: &str) -> i64 {
    digits.parse().unwrap_or(i64::MAX)
}

/// `time.Date(year, month, day, 0, 0, 0, 0, time.UTC)` с переносом месяца и
/// дня: 31-02 — 2 или 3 марта, месяц 13 — январь следующего года.
pub fn utc_date(year: i64, month: i64, day: i64) -> GoTime {
    let m0 = month - 1;
    gotime::utc_midnight(year + m0.div_euclid(12), m0.rem_euclid(12) + 1, day)
}

#[cfg(test)]
#[path = "anistar_tests.rs"]
mod tests;
