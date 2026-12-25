//! megapeer: фильмы, сериалы, документалистика, шоу и мультфильмы, без
//! входа (кука — из конфига). Порт `cron/megapeer` из jacred-go.
//!
//! Одна операция — `parse`: семь разделов по порядку, страницы `browse.php`
//! с 0 до `maxpage − 1`, пока на странице есть раздачи. Перед каждой
//! попыткой страницы — пауза 30, 60 или 90 с по кругу, до трёх попыток.
//! Страница годна, если это ответ 2xx с `id="logo"`. magnet — со страницы
//! раздачи у новой раздачи, при смене названия или если его нет. Сайт
//! отдаёт всё в CP1251.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::Value;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, decode_cp1251};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{
    BucketError, Draft, Torrent, as_string, find_by_tracker_id, gostr, merge_torrent, name_to_hash,
    search_name,
};

use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, go_replace, html_unescape};
use crate::{Ctx, ParseResult, ParserLog, Reply, RunFlag, Saved};

const TRACKER: &str = "megapeer";
/// `browsePageValidMarker`: признак настоящей страницы списка. Перед сайтом
/// бывает прокладка, которая отвечает 200 с ошибкой или капчей.
const VALID_MARKER: &str = r#"id="logo""#;
/// `parseDelayCycle`: пауза перед каждой попыткой страницы списка, по кругу
/// — чтобы не получать 429.
const DELAY_CYCLE: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(90),
];
const MAX_RETRIES: u32 = 3;
const CATEGORIES: [&str; 7] = ["80", "79", "6", "5", "55", "57", "76"];
/// Месяцы списка (`parseCreateTime`): сначала с пробелами по краям, затем
/// без них; в каждой позиции — первая подходящая пара по порядку.
const MONTHS: [(&str, &str); 28] = [
    (" янв ", ".01."),
    (" фев ", ".02."),
    (" мар ", ".03."),
    (" апр ", ".04."),
    (" мая ", ".05."),
    (" май ", ".05."),
    (" июн ", ".06."),
    (" июл ", ".07."),
    (" авг ", ".08."),
    (" сен ", ".09."),
    (" сент ", ".09."),
    (" окт ", ".10."),
    (" ноя ", ".11."),
    (" дек ", ".12."),
    ("янв", ".01."),
    ("фев", ".02."),
    ("мар", ".03."),
    ("апр", ".04."),
    ("мая", ".05."),
    ("май", ".05."),
    ("июн", ".06."),
    ("июл", ".07."),
    ("авг", ".08."),
    ("сен", ".09."),
    ("сент", ".09."),
    ("окт", ".10."),
    ("ноя", ".11."),
    ("дек", ".12."),
];

macro_rules! go_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

go_re!(ROW_SPLIT, r#"class="table_fon""#);
go_re!(CLEANUP_SPACE, r"[\n\r\t\x{00A0} ]+");
go_re!(FIRST_NAME_PART, r"(\[|/|\(|\|)");
go_re!(
    INLINE_YEAR,
    r"^([^/]+) / ([^/]+) / ([^/\(]+) \(([0-9]{4})\)"
);
go_re!(INLINE_YEAR2, r"^([^/\(]+) / ([^/\(]+) \(([0-9]{4})\)");
go_re!(INLINE_YEAR3, r"^([^/\(]+) \(([0-9]{4})\)");
go_re!(INLINE_YEAR4, r"^([^/]+) \[[^\]]+\] \(([0-9]{4})(\)|-)");
go_re!(
    INLINE_YEAR5,
    r"^([^/]+) / ([^/]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"
);
go_re!(
    INLINE_YEAR6,
    r"^([^/]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"
);
go_re!(INLINE_YEAR7, r"^([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)");
go_re!(
    SERIAL3,
    r"^([^/]+) / [^/]+ / [^/]+ / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"
);
go_re!(
    SERIAL2,
    r"^([^/]+) / [^/]+ / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"
);
go_re!(
    SERIAL1,
    r"^([^/]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"
);
go_re!(MP1, r"(?is)<td>([0-9]+ [^ ]+ [0-9]+)</td><td[^>]*>");
go_re!(MP2, r#"(?is)href="/(torrent/[0-9]+)"#);
go_re!(MP3, r#"(?is)class="url"[^>]*>([^<]+)</a>"#);
go_re!(MP4, r#"(?is)class="url">([^<]+)</a></td>"#);
go_re!(MP5, r#"(?is)<td align="right">([^<\n\r]+)"#);
go_re!(MP6, r#"(?is)alt="S">\s*<font [^>]+>([0-9]+)</font>"#);
go_re!(MP7, r#"(?is)alt="S"[^>]*>\s*<font[^>]*>([0-9]+)"#);
go_re!(MP8, r#"(?is)alt="L">\s*<font [^>]+>([0-9]+)</font>"#);
go_re!(MP9, r#"(?is)alt="L"[^>]*>\s*<font[^>]*>([0-9]+)"#);
go_re!(MAGNET, r#"(?i)href="(magnet:\?[^"]+)""#);
go_re!(DATE_LEADING_DIGIT, r"^[0-9]\.[0-9]{2}\.[0-9]{2}$");

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
    /// `parseDelayIndex`: номер следующей паузы. В Go он общий на процесс,
    /// здесь — на парсер, которых в процессе один.
    delay_index: AtomicU64,
    /// `dumpedEmpty`: пустые страницы, уже записанные в `Data/temp`.
    dumped: Mutex<HashSet<String>>,
}

/// Ответ `/cron/megapeer/parse`: с `by_category`, ошибок в нём не бывает.
pub fn reply(res: ParseResult) -> Reply {
    ParseResult::reply_by_category(Ok(res))
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            busy: AtomicBool::new(false),
            delay_index: AtomicU64::new(0),
            dumped: Mutex::default(),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.megapeer.clone()
    }

    /// `Parse`. Раздел без единой годной страницы сбрасывает сессию браузера
    /// домена: следующий прогон решит челлендж заново.
    pub async fn parse(&self, maxpage: i64) -> ParseResult {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return ParseResult::with_status("work");
        };
        if self.ctx.is_disabled(TRACKER) {
            return ParseResult::with_status("disabled");
        }
        let ts = self.settings();
        if ts.host.trim().is_empty() {
            return ParseResult::with_status("config missing");
        }
        if ts.cookie.trim().is_empty() {
            tracing::warn!("megapeer: warning: cookie is empty, CF-protected pages will fail");
        }
        let maxpage = maxpage.max(1);
        let mut res = ParseResult::with_status("ok");
        let mut per_category = BTreeMap::new();
        for cat in CATEGORIES {
            let (fetched, valid) = self
                .parse_category(cat, maxpage, &mut res, &mut per_category)
                .await;
            if fetched == 0 && !valid {
                tracing::warn!(
                    "megapeer: cat={cat} no valid response after retries, invalidating flare session"
                );
                self.ctx
                    .fetcher
                    .invalidate_session(ts.host.trim_end_matches('/'));
            } else if fetched == 0 {
                tracing::info!(
                    "megapeer: cat={cat} returned 0 items but page is valid — parser found no rows"
                );
            }
        }
        res.by_category = Some(Box::new(per_category));
        tracing::info!(
            "megapeer: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        res
    }

    /// `parseCategory`: страницы раздела до первой пустой (или негодной).
    /// Ошибка записи обрывает раздел, и счётчики этой страницы теряются.
    async fn parse_category(
        &self,
        cat: &str,
        maxpage: i64,
        res: &mut ParseResult,
        per_category: &mut BTreeMap<String, usize>,
    ) -> (usize, bool) {
        let mut cat_fetched = 0;
        let mut had_valid = false;
        for page in 0..maxpage {
            let (items, valid) = self.fetch_page(cat, page).await;
            had_valid |= valid;
            let n = items.len();
            res.fetched += n;
            *per_category.entry(cat.to_string()).or_default() += n;
            cat_fetched += n;
            if n == 0 {
                break;
            }
            match self.save(items).await {
                Ok(saved) => {
                    tracing::info!(
                        "megapeer: cat={cat} page {}/{maxpage} fetched={n} added={} skipped={} failed={}",
                        page + 1,
                        saved.added,
                        saved.skipped,
                        saved.failed
                    );
                    res.add(saved);
                }
                Err(e) => {
                    tracing::warn!("megapeer: cat={cat} save error: {e}");
                    break;
                }
            }
        }
        (cat_fetched, had_valid)
    }

    /// `fetchPage`: раздачи страницы и годна ли она. Годная страница без
    /// раздач пишется в `Data/temp`.
    async fn fetch_page(&self, cat: &str, page: i64) -> (Vec<Torrent>, bool) {
        let ts = self.settings();
        let url = format!(
            "{}/browse.php?cat={cat}&page={page}",
            request_host(&ts).trim_end_matches('/')
        );
        let body = self.browse_page(&url, cat).await;
        if !body.contains(VALID_MARKER) {
            return (Vec::new(), false);
        }
        let items = parse_page_html(
            ts.host.trim_end_matches('/'),
            cat,
            &body,
            GoTime::now(),
            &self.ctx.local_zone(),
        );
        if items.is_empty() {
            self.dump_empty_body(cat, page, &body);
        }
        (items, true)
    }

    /// `getBrowsePage`: до трёх попыток, перед каждой — пауза из круга.
    /// Пусто — годной страницы нет; 503 (браузер недоступен) не повторяется.
    async fn browse_page(&self, url: &str, cat: &str) -> String {
        let ts = self.settings();
        let host = request_host(&ts).trim_end_matches('/').to_string();
        let headers = [
            ("dnt", "1".to_string()),
            ("pragma", "no-cache".to_string()),
            ("referer", format!("{host}/cat/{cat}")),
            ("sec-fetch-dest", "document".to_string()),
            ("sec-fetch-mode", "navigate".to_string()),
            ("sec-fetch-site", "same-origin".to_string()),
            ("sec-fetch-user", "?1".to_string()),
            ("upgrade-insecure-requests", "1".to_string()),
        ];
        for attempt in 1..=MAX_RETRIES {
            let delay = self.next_delay();
            tracing::info!(
                "megapeer: cat={cat} attempt {attempt}/{MAX_RETRIES} sleeping {}s before request",
                delay.as_secs()
            );
            self.ctx.fixed_pause(delay).await;
            let opts = FetchOptions {
                method: "GET".into(),
                extra_headers: headers
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), v.clone()))
                    .collect(),
                ..FetchOptions::default()
            };
            let r = match self.ctx.fetcher.request(url, &ts, opts).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("megapeer: cat={cat} fetch error url={url} err={e}");
                    continue;
                }
            };
            let body = decode_cp1251(&r.body);
            let has_marker = body.contains(VALID_MARKER);
            if (200..300).contains(&r.status) && has_marker {
                return body;
            }
            if r.status == 503 {
                tracing::warn!("megapeer: cat={cat} flaresolverr unavailable status=503 url={url}");
                return String::new();
            }
            tracing::warn!(
                "megapeer: cat={cat} invalid page status={} hasMarker={has_marker} bodyLen={}, retry {attempt}/{MAX_RETRIES} after next cycle delay",
                r.status,
                body.len()
            );
        }
        String::new()
    }

    /// `nextParseDelay`.
    fn next_delay(&self) -> Duration {
        let i = self.delay_index.fetch_add(1, Ordering::Relaxed);
        DELAY_CYCLE[(i % DELAY_CYCLE.len() as u64) as usize]
    }

    /// `dumpEmptyBody`: годная страница без раздач — в
    /// `Data/temp/megapeer-empty-cat-<раздел>-page-<страница>.html`, один раз
    /// на раздел и страницу.
    fn dump_empty_body(&self, cat: &str, page: i64, body: &str) {
        if !self.dumped.lock().unwrap().insert(format!("{cat}/{page}")) {
            return;
        }
        let dir = self.ctx.db.data_dir().join("temp");
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let path = dir.join(format!("megapeer-empty-cat-{cat}-page-{page}.html"));
        if std::fs::write(&path, body).is_ok() {
            tracing::info!(
                "megapeer: dumped empty page body to {} (bodyLen={})",
                path.display(),
                body.len()
            );
        }
    }

    /// `saveTorrents`. Раздача, которой нет по адресу, ищется в бакете по
    /// номеру и переезжает на новый адрес. magnet — со страницы раздачи, не
    /// вышло — `failed`. `Err` — бакет не прочитался.
    async fn save(&self, items: Vec<Torrent>) -> Result<Saved, BucketError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.megapeer.log,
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
                    .expect("open bucket")?;
                buckets.insert(key.clone(), b);
            }
            let url = as_string(incoming.get("url")).trim().to_string();
            if url.is_empty() {
                n.skipped += 1;
                continue;
            }
            let bucket = buckets.get_mut(&key).expect("bucket");
            let mut existing = bucket.get(&url).cloned();
            let mut moved = false;
            if existing.is_none()
                && let Some(old) = find_by_tracker_id(bucket, TRACKER, &url)
            {
                existing = bucket.remove(&old);
                moved = true;
            }
            let exists = existing.is_some();
            let existing = existing.flatten();
            let old = |k: &str| {
                existing
                    .as_ref()
                    .map(|t| as_string(t.get(k)).trim().to_string())
                    .unwrap_or_default()
            };
            let title = as_string(incoming.get("title")).into_owned();
            let need_magnet = !exists || old("title") != title.trim() || old("magnet").is_empty();
            if need_magnet {
                match self.download_magnet(&url).await {
                    Ok(magnet) if !magnet.trim().is_empty() => {
                        incoming.insert("magnet".into(), Value::from(magnet));
                    }
                    _ => {
                        plog.failed(&url, &title);
                        n.failed += 1;
                        continue;
                    }
                }
            }
            let had_record = existing.is_some();
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            let bucket = buckets.get_mut(&key).expect("bucket");
            if !r.changed {
                // Как в Go: запись в бакете меняется на месте (кроме
                // переехавшей — её прежний адрес уже удалён).
                if had_record
                    && !moved
                    && let Some(t) = r.torrent
                {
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

    /// `downloadMagnet`: magnet со страницы раздачи (CP1251). Ошибка запроса,
    /// ответ не 2xx и страница без magnet — ошибка.
    async fn download_magnet(&self, url: &str) -> Result<String, String> {
        if url.trim().is_empty() {
            return Ok(String::new());
        }
        let r = self
            .ctx
            .fetcher
            .get(url, &self.settings())
            .await
            .map_err(|e| format!("magnet page failed for {url}: {e}"))?;
        if !(200..300).contains(&r.status) {
            return Err(format!("magnet page status={} for {url}", r.status));
        }
        let body = decode_cp1251(&r.body);
        MAGNET
            .captures(&body)
            .map(|m| html_unescape(&m[1]))
            .ok_or_else(|| format!("magnet not found on page {url}"))
    }
}

/// `requestHost`: `alias`, иначе `host`, без пробелов по краям.
fn request_host(ts: &TrackerSettings) -> &str {
    let alias = ts.alias.trim();
    if alias.is_empty() {
        ts.host.trim()
    } else {
        alias
    }
}

/// `reFind`: первая группа, разэкранированная, с пробелами, NUL и NBSP,
/// сжатыми в один пробел, и обрезанная.
fn re_find(re: &Regex, row: &str) -> String {
    let Some(m) = re.captures(row) else {
        return String::new();
    };
    let s = html_unescape(m[1].trim()).replace('\0', " ");
    let s = CLEANUP_SPACE.replace_all(&s, " ");
    s.replace('\u{a0}', " ").trim().to_string()
}

/// `parsePageHTML`: строки списка, начиная со второго куска после
/// `class="table_fon"`.
pub fn parse_page_html(
    host: &str,
    cat: &str,
    body: &str,
    now: GoTime,
    local: &TimeZone,
) -> Vec<Torrent> {
    let stamp = gotime::format_rfc3339_nano(now);
    let mut out = Vec::new();
    for row in ROW_SPLIT.split(body).skip(1) {
        let Some(create_time) = parse_create_time(&re_find(&MP1, row), local) else {
            continue;
        };
        let url_path = re_find(&MP2, row);
        let mut title = re_find(&MP3, row);
        if title.is_empty() {
            title = re_find(&MP4, row);
        }
        let size_name = re_find(&MP5, row);
        if title.is_empty() || url_path.is_empty() {
            continue;
        }
        let mut sid = re_find(&MP6, row);
        if sid.is_empty() {
            sid = re_find(&MP7, row);
        }
        let mut pir = re_find(&MP8, row);
        if pir.is_empty() {
            pir = re_find(&MP9, row);
        }
        let (mut name, original, relased) = parse_title(cat, &title);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        let types = types_for_category(cat);
        if name.is_empty() || types.is_empty() {
            continue;
        }
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: types.iter().map(|t| (*t).to_string()).collect(),
                url: format!(
                    "{}/{}",
                    host.trim_end_matches('/'),
                    url_path.trim_start_matches('/')
                ),
                title,
                sid: atoi(&sid),
                pir: atoi(&pir),
                size_name,
                create_time: gotime::format_rfc3339_nano(create_time),
                update_time: stamp.clone(),
                search_name: search_name(&name),
                search_orig: search_name(first_non_empty(&[&original, &name])),
                name,
                original_name: original,
                relased,
                ..TorrentRecord::default()
            }
            .to_map(),
        );
    }
    out
}

/// `parseTitle`: имя, оригинал и год по шаблонам раздела.
pub fn parse_title(cat: &str, title: &str) -> (String, String, i64) {
    let pick = |re: &Regex, name: usize, orig: Option<usize>, year: usize| {
        re.captures(title).map(|m| {
            (
                m[name].trim().to_string(),
                orig.map_or_else(String::new, |i| m[i].trim().to_string()),
                year_atoi(&m[year]),
            )
        })
    };
    let has_slash = title.contains(" / ");
    let has_brackets = title.contains('[') && title.contains(']');
    let found = match cat {
        "80" => pick(&INLINE_YEAR, 1, Some(3), 4).or_else(|| pick(&INLINE_YEAR2, 1, Some(2), 3)),
        "79" => pick(&INLINE_YEAR3, 1, None, 2),
        "6" => pick(&SERIAL3, 1, Some(2), 3)
            .or_else(|| pick(&SERIAL2, 1, Some(2), 3))
            .or_else(|| pick(&SERIAL1, 1, Some(2), 3)),
        "5" => pick(&INLINE_YEAR4, 1, None, 2),
        "55" | "57" | "76" if has_slash && has_brackets => {
            pick(&INLINE_YEAR5, 1, Some(3), 4).or_else(|| pick(&INLINE_YEAR6, 1, Some(2), 3))
        }
        "55" | "57" | "76" if has_slash => {
            pick(&INLINE_YEAR, 1, Some(3), 4).or_else(|| pick(&INLINE_YEAR2, 1, Some(2), 3))
        }
        "55" | "57" | "76" if has_brackets => pick(&INLINE_YEAR7, 1, None, 2),
        "55" | "57" | "76" => pick(&INLINE_YEAR3, 1, None, 2),
        _ => None,
    };
    found.unwrap_or_default()
}

/// `fallbackName`: название до первого `[`, `/`, `(` или `|`.
pub fn fallback_name(title: &str) -> String {
    FIRST_NAME_PART
        .splitn(title, 2)
        .next()
        .unwrap_or(title)
        .trim()
        .to_string()
}

/// `typesForCategory`.
pub fn types_for_category(cat: &str) -> &'static [&'static str] {
    match cat {
        "80" | "79" => &["movie"],
        "6" | "5" => &["serial"],
        "55" => &["docuserial", "documovie"],
        "57" => &["tvshow"],
        "76" => &["multfilm", "multserial"],
        _ => &[],
    }
}

/// `parseCreateTime`: «8 Мая 26» — полночь в местной зоне. Месяц меняется на
/// `.MM.`, пробелы убираются, день из одной цифры дополняется нулём, затем
/// `time.ParseInLocation("02.01.06", …)`. `None` — дата не разобралась.
pub fn parse_create_time(line: &str, local: &TimeZone) -> Option<GoTime> {
    let line = gostr::to_lower(line.trim());
    let line = go_replace(&format!(" {line} "), &MONTHS);
    let mut line = line.replace(' ', "").trim().to_string();
    if DATE_LEADING_DIGIT.is_match(&line) {
        line.insert(0, '0');
    }
    let (day, rest) = crate::godate::fixed2(&line)?;
    let rest = rest.strip_prefix('.')?;
    let (month, rest) = crate::godate::fixed2(rest)?;
    let rest = rest.strip_prefix('.')?;
    let (yy, rest) = crate::godate::two_char_year(rest)?;
    if !rest.is_empty() {
        return None;
    }
    let year = if yy >= 69 { yy + 1900 } else { yy + 2000 };
    crate::godate::civil_in(year, month, day, 0, 0, local)
}

/// `fileTime`: `updateTime`, затем `createTime` (RFC 3339), иначе сейчас.
fn file_time(t: Option<&Torrent>) -> GoTime {
    for key in ["updateTime", "createTime"] {
        let s = t.map(|t| as_string(t.get(key))).unwrap_or_default();
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        if let Some(when) = gotime::parse_rfc3339_strict(s) {
            return when;
        }
    }
    GoTime::now()
}

/// `strconv.Atoi` по строке из цифр: пусто — 0, переполнение — MaxInt64.
fn atoi(digits: &str) -> i64 {
    if digits.is_empty() {
        return 0;
    }
    digits.parse().unwrap_or(i64::MAX)
}

/// `atoi` пакета: год из четырёх цифр.
fn year_atoi(s: &str) -> i64 {
    s.trim().parse().unwrap_or(0)
}

#[cfg(test)]
#[path = "megapeer_tests.rs"]
mod tests;
