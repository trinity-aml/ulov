//! rudub (бывший BaibaKoTV) — студия озвучки. Маршрут один —
//! `/cron/rudub/parse?limit_page=N`, задач и циклов нет.
//!
//! **Не порт.** Go-шный `cron/rudub` читает карточки `browse.php`, а сайт
//! переехал на другой движок: `browse.php` отвечает 404 на всех зеркалах
//! (2026-12-25), и Go не собирает ничего. Здесь — разбор нынешнего сайта.
//!
//! - Каталог `/serials/page/N/` открыт гостям, новые и обновлённые сезоны —
//!   первыми. В карточке — номер, день и число серий; оригинала и ссылок на
//!   `.torrent` нет, они на странице `/article/N`.
//! - Берутся только 1080p и 2160p, как в Go. `.torrent` отдаётся гостю.
//! - Адрес записи — `https://rudub.world/article/N#1080p`: rudub.world
//!   отвечает редиректом на живое зеркало и путь сохраняет. От зеркала из
//!   настроек адрес не зависит, иначе его смена завела бы все раздачи заново.
//! - Номера прежние: `details.php?id=N` в базе — та же раздача, и запись
//!   переезжает на новый адрес.
//! - Зеркало: если `host` из настроек не отдаёт каталог, адрес берётся с
//!   rudub.site, проверяется и записывается в `init.yaml`.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, FetchResult};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Bucket, merge_torrent, name_to_hash};

use crate::goregex::re;
use crate::lostfilm::torrent_bytes_to_size_name;
use crate::record::TorrentRecord;
use crate::save::{ParserLog, Saved};
use crate::text::{first_non_empty, html_unescape, strip_tags_and_collapse_spaces};
use crate::torrent::torrent_to_magnet_public_trackers;
use crate::{CronError, Ctx, ParseResult, RunFlag, STATUS_WORK_LOGIN};

const TRACKER: &str = "rudub";

/// Страница студии с адресом живого зеркала.
const MIRROR_PAGE: &str = "https://rudub.site/";

/// Начало адреса записи, одно на все зеркала.
const RECORD_HOST: &str = "https://rudub.world";

const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

const TORRENT_ACCEPT: &str = "application/x-bittorrent,application/octet-stream;q=0.9,*/*;q=0.8";

static MIRROR: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?is)class="[^"]*\brdb-mirror\b[^"]*"[^>]*>\s*<a\s[^>]*href="(https?://[a-z0-9.-]+(?::[0-9]+)?)(?:/[^"]*)?""#,
    )
});
static CARD_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r#"data-release-day=""#));
static CARD_DAY: LazyLock<Regex> = LazyLock::new(|| re(r#"^([0-9]{4}-[0-9]{2}-[0-9]{2})""#));
static CARD_ID: LazyLock<Regex> =
    LazyLock::new(|| re(r#"href="[^"]*/article/([0-9]+)/?"[^>]*itemprop="url""#));
static CARD_META: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?s)class="poster__meta[^"]*"[^>]*>(.*?)</div>"#));
static H1: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<h1[^>]*>(.*?)</h1>"));
static ORIGINAL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?s)class="page__original-title"[^>]*>(.*?)</div>"#));
static SEASON_TEXT: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?s)class="page__season-text"[^>]*>(.*?)(?:<span|</div>)"#));
/// «Имя — 38 сезон (2026)»; у спецвыпуска — «Имя (2026)».
static HEADING: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(.*?)(?:\s+[—–-]\s+([0-9]{1,3})\s+сезон)?(?:\s+\(([0-9]{4})\))?$"));
/// «12 серий из 15», «1 серия».
static EPISODES: LazyLock<Regex> =
    LazyLock::new(|| re(r"([0-9]{1,4})\s+сери[яий](?:\s+из\s+([0-9]{1,4}))?"));
static TORRENT_LINK: LazyLock<Regex> =
    LazyLock::new(|| re(r#"href="[^"]*(/dl/([0-9]+)/([^/"]+)/?)"[^>]*>([^<]*)<"#));

/// Карточка каталога.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub id: String,
    /// День раздачи или последнего обновления, `ГГГГ-ММ-ДД`.
    pub day: String,
    /// «2026 · 1 сезон, 3 серии».
    pub meta: String,
}

/// Страница сезона или спецвыпуска.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub name: String,
    pub original: String,
    pub season: i64,
    pub episodes: i64,
    pub total: i64,
    pub year: i64,
    pub torrents: Vec<Link>,
}

/// `.torrent` 1080p или 2160p.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub quality: i64,
    /// Путь от корня зеркала.
    pub path: String,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
    mirror_page: String,
    /// День и число серий карточек, чьи раздачи уже записаны: страница сезона
    /// запрашивается снова, только когда они поменялись. Живёт до перезапуска.
    seen: Mutex<HashMap<String, Card>>,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            busy: AtomicBool::new(false),
            mirror_page: MIRROR_PAGE.into(),
            seen: Mutex::default(),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.rudub.clone()
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, HashMap<String, Card>> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn delay(&self) {
        self.ctx.delay(self.settings().parse_delay).await;
    }

    /// До `limit_page` страниц каталога (0 и меньше — 10, больше 100 — 100).
    pub async fn parse(&self, limit_page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        let host = self.settings().host;
        let host = host.trim().trim_end_matches('/');
        if host.is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }

        let mut res = ParseResult::with_status("ok");
        let (base, mut cards) = match self.open_catalogue(host).await {
            Ok(opened) => opened,
            Err(e) => {
                res.status = "error".into();
                return Err((res, e));
            }
        };
        let limit = clamp_limit(limit_page);
        for page in 1..=limit {
            if page > 1 {
                self.delay().await;
                cards = match self.catalogue_page(&base, page).await {
                    Ok(cards) => cards,
                    Err(e) => {
                        tracing::info!("rudub: page {page} failed: {e}");
                        res.failed += 1;
                        break;
                    }
                };
                // За последней страницей сайт отвечает 404.
                if cards.is_empty() {
                    break;
                }
            }
            let mut n = Saved::default();
            for card in &cards {
                if self.seen().get(&card.id) == Some(card) {
                    n.skipped += 1;
                    continue;
                }
                let failed = n.failed;
                if let Err(e) = self.save_card(&base, card, &mut n).await {
                    res.fetched += cards.len();
                    res.add(n);
                    if e.not_authorized {
                        res.status = STATUS_WORK_LOGIN.into();
                    }
                    return Err((res, e));
                }
                if n.failed == failed {
                    self.seen().insert(card.id.clone(), card.clone());
                }
            }
            res.fetched += cards.len();
            res.add(n);
            tracing::info!(
                "rudub: page {page}/{limit} fetched={} added={} updated={} skipped={} failed={}",
                cards.len(),
                n.added,
                n.updated,
                n.skipped,
                n.failed
            );
        }
        tracing::info!(
            "rudub: done fetched={} added={} updated={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.updated,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// Адрес, который отдаёт каталог, и первая страница: `host` из настроек (две
    /// попытки), иначе зеркало с rudub.site. Рабочее зеркало записывается в
    /// `init.yaml`; не записалось — обход всё равно идёт по нему.
    async fn open_catalogue(&self, host: &str) -> Result<(String, Vec<Card>), CronError> {
        let mut why = String::new();
        for attempt in 0..2 {
            if attempt > 0 {
                self.delay().await;
            }
            match self.first_page(host).await {
                Ok(cards) => return Ok((host.to_string(), cards)),
                Err(e) => why = e.to_string(),
            }
        }
        let down = |rest: String| CronError::new(format!("rudub: {host}: {why}; {rest}"));
        let mirror = self
            .find_mirror()
            .await
            .map_err(|e| down(format!("{}: {e}", self.mirror_page)))?;
        if mirror.eq_ignore_ascii_case(host) {
            return Err(down(format!("{} names the same address", self.mirror_page)));
        }
        self.delay().await;
        let cards = self
            .first_page(&mirror)
            .await
            .map_err(|e| down(format!("mirror {mirror}: {e}")))?;
        match self.ctx.save_tracker_host("Rudub", &mirror).await {
            Ok(()) => tracing::warn!(
                "rudub: {host}: {why}; switched to the mirror {mirror}, saved to init.yaml"
            ),
            Err(e) => {
                tracing::warn!("rudub: {host}: {why}; using the mirror {mirror}, not saved: {e}")
            }
        }
        Ok((mirror, cards))
    }

    async fn first_page(&self, base: &str) -> Result<Vec<Card>, CronError> {
        match self.catalogue_page(base, 1).await? {
            cards if cards.is_empty() => Err(CronError::new("the page is not a catalogue")),
            cards => Ok(cards),
        }
    }

    /// Адрес зеркала с rudub.site. Кука трекера туда не уходит.
    async fn find_mirror(&self) -> Result<String, CronError> {
        let mut ts = self.settings();
        ts.cookie.clear();
        let res = self.get(&self.mirror_page, &ts, &[]).await?;
        if res.status >= 400 {
            return Err(CronError::new(format!("http {}", res.status)));
        }
        mirror_from_page(&res.text()).ok_or_else(|| CronError::new("no mirror on the page"))
    }

    /// Карточки страницы каталога; 404 после первой — пусто.
    async fn catalogue_page(&self, base: &str, page: i64) -> Result<Vec<Card>, CronError> {
        let url = if page > 1 {
            format!("{base}/serials/page/{page}/")
        } else {
            format!("{base}/serials/")
        };
        let res = self.get(&url, &self.settings(), &[]).await?;
        if res.status == 404 && page > 1 {
            return Ok(Vec::new());
        }
        if res.status >= 400 {
            return Err(CronError::new(format!("http {}", res.status)));
        }
        Ok(parse_catalogue(&res.text()))
    }

    async fn get(
        &self,
        url: &str,
        ts: &TrackerSettings,
        headers: &[(&str, &str)],
    ) -> Result<FetchResult, CronError> {
        let opts = FetchOptions {
            user_agent: BROWSER_UA.into(),
            extra_headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            ..FetchOptions::default()
        };
        self.ctx
            .fetcher
            .request(url, ts, opts)
            .await
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// Страница сезона и её раздачи — в базу. Ошибка — только та, что обрывает
    /// прогон.
    async fn save_card(&self, base: &str, card: &Card, n: &mut Saved) -> Result<(), CronError> {
        self.delay().await;
        let page = format!("{base}/article/{}", card.id);
        let body = match self.get(&page, &self.settings(), &[]).await {
            Ok(res) if res.status < 400 => res.text(),
            Ok(res) => {
                tracing::info!("rudub: article {} failed: http {}", card.id, res.status);
                n.failed += 1;
                return Ok(());
            }
            Err(e) => {
                tracing::info!("rudub: article {} failed: {e}", card.id);
                n.failed += 1;
                return Ok(());
            }
        };
        let Some(release) = parse_release(&body, &card.id) else {
            tracing::info!("rudub: article {} is not a release page", card.id);
            n.failed += 1;
            return Ok(());
        };
        let key = name_to_hash(&release.name, &release.original);
        // Анонс без .torrent и одни 720p.
        if release.torrents.is_empty() || key == ":" {
            n.skipped += 1;
            return Ok(());
        }
        for link in &release.torrents {
            self.save_torrent(base, &page, card, &release, link, &key, n)
                .await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn save_torrent(
        &self,
        base: &str,
        page: &str,
        card: &Card,
        release: &Release,
        link: &Link,
        key: &str,
        n: &mut Saved,
    ) -> Result<(), CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.rudub.log,
        );
        let url = format!("{RECORD_HOST}/article/{}#{}p", card.id, link.quality);
        let title = release_title(release, link.quality);

        let db = self.ctx.db.clone();
        let k = key.to_string();
        let mut bucket = tokio::task::spawn_blocking(move || db.open_draft(&k))
            .await
            .map_err(|e| CronError::new(e.to_string()))?
            .map_err(|e| CronError::new(e.to_string()))?;
        if !bucket.contains_key(&url)
            && let Some(old) = old_url(&bucket, &card.id, link.quality)
            && let Some(t) = bucket.remove(&old)
        {
            bucket.insert(url.clone(), t);
        }
        let existing = bucket.get(&url).cloned().flatten();
        let field = |k: &str| {
            existing
                .as_ref()
                .map(|t| ulov_filedb::as_string(t.get(k)).into_owned())
                .unwrap_or_default()
        };
        let day = parse_day(&card.day);
        // Серию могли и перезалить: день новее, а число серий то же.
        let renewed =
            gotime::parse_rfc3339_strict(&field("createTime")).is_none_or(|old| old < day);
        let (mut magnet, mut size_name) = (field("magnet"), String::new());
        if magnet.trim().is_empty() || field("title") != title || renewed {
            self.delay().await;
            let data = match self.download(&format!("{base}{}", link.path), page).await? {
                Ok(data) => data,
                Err(e) => {
                    tracing::info!("rudub: torrent {} failed: {e}", link.path);
                    plog.failed(&url, &title);
                    n.failed += 1;
                    return Ok(());
                }
            };
            match torrent_to_magnet_public_trackers(&data) {
                Ok(m) => magnet = m,
                Err(e) => {
                    tracing::info!("rudub: torrent {} failed: {e}", link.path);
                    plog.failed(&url, &title);
                    n.failed += 1;
                    return Ok(());
                }
            }
            size_name = torrent_bytes_to_size_name(&data);
        }

        let now = GoTime::now();
        // quality не ставится: UpdateFullDetails пропускает запись с quality и
        // _sn, и у новой раздачи не было бы сезонов и голосов.
        let incoming = TorrentRecord {
            tracker_name: TRACKER.into(),
            types: vec![
                if release.season > 0 {
                    "serial"
                } else {
                    "movie"
                }
                .into(),
            ],
            url: url.clone(),
            title: title.clone(),
            name: release.name.clone(),
            original_name: release.original.clone(),
            sid: 1,
            size_name,
            magnet,
            relased: release.year,
            create_time: gotime::format_rfc3339_utc(day),
            update_time: gotime::format_rfc3339_utc(now),
            ..TorrentRecord::default()
        }
        .to_map();
        let merged = merge_torrent(existing, &incoming, cfg.tracks_attempt);
        if !merged.changed {
            n.skipped += 1;
            return Ok(());
        }
        bucket.insert(url.clone(), merged.torrent);
        if merged.is_new {
            plog.added(&url, &title);
            n.added += 1;
        } else {
            plog.updated(&url, &title);
            n.updated += 1;
        }
        let db = self.ctx.db.clone();
        let k = key.to_string();
        tokio::task::spawn_blocking(move || db.save_draft(&k, bucket, now))
            .await
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `.torrent`. Внешняя ошибка — скачивание закрыто гостям (401, 403 или
    /// HTML вместо файла): так отказала бы каждая строка.
    async fn download(
        &self,
        url: &str,
        referer: &str,
    ) -> Result<Result<Vec<u8>, CronError>, CronError> {
        let headers = [("Referer", referer), ("Accept", TORRENT_ACCEPT)];
        let res = match self.get(url, &self.settings(), &headers).await {
            Ok(res) => res,
            Err(e) => return Ok(Err(e)),
        };
        if matches!(res.status, 401 | 403) {
            return Err(CronError::not_authorized(format!(
                "rudub: download http {}",
                res.status
            )));
        }
        if res.status >= 400 {
            return Ok(Err(CronError::new(format!("http {}", res.status))));
        }
        if res.body.trim_ascii_start().starts_with(b"<") {
            return Err(CronError::not_authorized(
                "rudub: a page came instead of a .torrent, the site needs Rudub.cookie now",
            ));
        }
        Ok(Ok(res.body))
    }
}

/// Число страниц `parse`: 0 и меньше — 10, больше 100 — 100.
pub fn clamp_limit(limit_page: i64) -> i64 {
    match limit_page {
        ..=0 => 10,
        n => n.min(100),
    }
}

/// Адрес зеркала (схема и хост) со страницы rudub.site.
pub fn mirror_from_page(html: &str) -> Option<String> {
    MIRROR.captures(html).map(|m| m[1].to_ascii_lowercase())
}

/// Карточки каталога. Карточка без номера пропускается.
pub fn parse_catalogue(html: &str) -> Vec<Card> {
    CARD_SPLIT
        .split(html)
        .skip(1)
        .filter_map(|part| {
            Some(Card {
                id: CARD_ID.captures(part)?[1].to_string(),
                day: CARD_DAY
                    .captures(part)
                    .map_or_else(String::new, |m| m[1].to_string()),
                meta: capture_text(&CARD_META, part),
            })
        })
        .collect()
}

/// Страница раздачи. `None` — без имени: не страница раздачи.
pub fn parse_release(html: &str, id: &str) -> Option<Release> {
    let heading = capture_text(&H1, html);
    let m = HEADING.captures(&heading)?;
    let name = m[1].trim().to_string();
    if name.is_empty() {
        return None;
    }
    let number = |g: Option<regex::Match>| g.and_then(|g| g.as_str().parse().ok()).unwrap_or(0);
    let season_text = capture_text(&SEASON_TEXT, html);
    let (episodes, total) = EPISODES
        .captures(&season_text)
        .map_or((0, 0), |m| (number(m.get(1)), number(m.get(2))));
    let mut torrents: Vec<Link> = Vec::new();
    for m in TORRENT_LINK.captures_iter(html).filter(|m| &m[2] == id) {
        let label = format!("{} {}", &m[3], &m[4]).to_lowercase();
        let quality = if label.contains("2160") || label.contains("4k") {
            2160
        } else if label.contains("1080") {
            1080
        } else {
            continue;
        };
        if torrents.iter().all(|t| t.quality != quality) {
            torrents.push(Link {
                quality,
                path: m[1].to_string(),
            });
        }
    }
    let original = capture_text(&ORIGINAL, html);
    Some(Release {
        original: first_non_empty(&[&original, &name]).to_string(),
        season: number(m.get(2)),
        year: number(m.get(3)),
        name,
        episodes,
        total,
        torrents,
    })
}

/// «Симпсоны / The Simpsons / 38 сезон (1-12 из 15) [2026, 1080p]».
pub fn release_title(r: &Release, quality: i64) -> String {
    let mut out = r.name.clone();
    if r.original != r.name {
        out.push_str(&format!(" / {}", r.original));
    }
    if r.season > 0 {
        out.push_str(&format!(" / {} сезон", r.season));
        if r.episodes > 0 {
            let total = r.total.max(r.episodes);
            out.push_str(&match r.episodes {
                1 => format!(" (1 из {total})"),
                n => format!(" (1-{n} из {total})"),
            });
        }
    }
    if r.year > 0 {
        out.push_str(&format!(" [{}, {quality}p]", r.year));
    } else {
        out.push_str(&format!(" [{quality}p]"));
    }
    out
}

/// Запись той же раздачи под адресом прежнего сайта. В бакете бывают и чужие
/// `details.php?id=N`: они у kinozal и bitru.
fn old_url(bucket: &Bucket, id: &str, quality: i64) -> Option<String> {
    let tail = format!("/details.php?id={id}");
    bucket
        .iter()
        .find(|(url, t)| {
            url.ends_with(&tail)
                && t.as_ref().is_some_and(|t| {
                    ulov_filedb::as_string(t.get("trackerName")) == TRACKER
                        && t.get("quality").and_then(serde_json::Value::as_i64) == Some(quality)
                })
        })
        .map(|(url, _)| url.clone())
}

/// Полночь дня карточки по UTC; негодный день — сейчас.
fn parse_day(day: &str) -> GoTime {
    let mut parts = day.split('-').map(|p| p.parse::<i64>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    let (y, m, d) = (next(), next(), next());
    if y > 0 && (1..=12).contains(&m) && (1..=gotime::month_days(y, m)).contains(&d) {
        gotime::utc_midnight(y, m, d)
    } else {
        GoTime::now()
    }
}

/// Первая группа без тегов и сущностей; NBSP — пробел, пробелы схлопнуты.
fn capture_text(re: &Regex, html: &str) -> String {
    re.captures(html).map_or_else(String::new, |m| {
        let text = html_unescape(&strip_tags_and_collapse_spaces(&m[1]));
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    })
}

#[cfg(test)]
#[path = "rudub_tests.rs"]
mod tests;
