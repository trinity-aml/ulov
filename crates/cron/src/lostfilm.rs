//! LostFilm — публичный каталог с magnet-ссылками, доступными только по
//! cookie. Порт `cron/lostfilm/lostfilm.go` из jacred-go.
//!
//! Маршруты: `parse`, `parsepages`, `parseseasonpacks`, `verifypage`, `stats`.
//! У LostFilm нет входа: cookie копируется из браузера и перед обходом
//! проверяется по гостевой панели на главной странице.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use ulov_config::TrackerSettings;
use ulov_filedb::gostr;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, merge_torrent, name_to_hash};

use crate::gojson::go_lossy_utf8;
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::html_unescape;
use crate::torrent::torrent_to_magnet_no_trackers;
use crate::{CronError, Ctx, ParserLog, Reply, RunFlag};

const TRACKER: &str = "lostfilm";
const LOSTFILM_MARK: &str = "LostFilm.TV";

macro_rules! go_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

go_re!(PAGE_COUNT, r"/new/page_(\d+)");
go_re!(
    INNER_LINK,
    r#"<div\s+class="inner-box--link\s+main"[^>]*><a\s+href="([^"]+)"[^>]*>([^<]+)</a></div>"#
);
go_re!(
    EPISODE_LINK,
    r#"<a\s[^>]*href="[^"]*?(/series/([^/"]+)/season_(\d+)/episode_(\d+)/)[^"]*"[^>]*>([\s\S]*?)</a>"#
);
go_re!(SEASON_INFO, r"(\d+)\s*сезон\s*(\d+)\s*серия");
go_re!(DATE, r"(\d{2}\.\d{2}\.\d{4})");
go_re!(
    NEW_MOVIE,
    r#"<a\s+class="new-movie"\s+href="(?:https?://[^"]+)?(/series/[^"]+)"[^>]*title="([^"]*)"[^>]*>([\s\S]*?)</a>"#
);
go_re!(V_LINK, r#"href="(/V/\?[^"]+)""#);
go_re!(
    INLINE_DATE,
    r#"<div\s+class="date"[^>]*>(\d{2}\.\d{2}\.\d{4})</div>"#
);
go_re!(
    INLINE_TITLE,
    r#"<div\s+class="title"[^>]*>\s*([^<]+)\s*</div>"#
);
go_re!(QUALITY_SD, r"\bSD\b");
go_re!(
    PLAY_EPISODE_THREE,
    r"PlayEpisode\s*\(\s*'(\d+)'\s*,\s*'(\d+)'\s*,\s*'(\d+)'\s*\)"
);
go_re!(
    PLAY_THREE,
    r"Play(?:Movie|Episode)\s*\(\s*'(\d+)'\s*,\s*'(\d+)'\s*,\s*'(\d+)'\s*\)"
);
go_re!(SEASON_QUERY, r"[?&]s=(\d+)");
go_re!(SERIES_KEY, r"^series/([^/]+)(?:/|$)");

/// Точный ответ `ParseResult` LostFilm: в отличие от общего результата у него
/// есть счётчики cache/magnet/pages и все нулевые поля сериализуются.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParseResult {
    pub status: String,
    pub fetched: usize,
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
    pub from_cache: usize,
    pub without_mag: usize,
    pub total_pages: i64,
    pub parsed_pages: usize,
}

impl ParseResult {
    fn with_status(status: &str) -> ParseResult {
        ParseResult {
            status: status.into(),
            ..ParseResult::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyItem {
    pub title: String,
    pub date_str: String,
    pub relased: i64,
    pub url: String,
    pub source: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsResult {
    pub total: usize,
    pub with_magnet: usize,
    pub without_magnet: usize,
    pub keys_count: usize,
    /// Go's nil `[]string` is JSON `null` when there are no LostFilm keys.
    pub keys: Option<Vec<String>>,
    pub keys_more: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MagnetQuality {
    magnet: String,
    quality: String,
    size_name: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PageCounters {
    fetched: usize,
    added: usize,
    updated: usize,
    skipped: usize,
    failed: usize,
    from_cache: usize,
    without_mag: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Saved {
    added: usize,
    updated: usize,
    skipped: usize,
    failed: usize,
    from_cache: usize,
    without_mag: usize,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
    v_page_reported: AtomicBool,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            busy: AtomicBool::new(false),
            v_page_reported: AtomicBool::new(false),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.lostfilm.clone()
    }

    /// `Parse`: страница 1 и весь диапазон, найденный в pager.
    pub async fn parse(&self) -> Result<ParseResult, Box<(ParseResult, CronError)>> {
        self.parse_range(1, 0).await
    }

    /// `ParsePages`: отрицательная/нулевая левая граница становится 1,
    /// правая меньше левой — левой.
    pub async fn parse_pages(
        &self,
        mut page_from: i64,
        mut page_to: i64,
    ) -> Result<ParseResult, Box<(ParseResult, CronError)>> {
        if page_from < 1 {
            page_from = 1;
        }
        if page_to < page_from {
            page_to = page_from;
        }
        self.parse_range(page_from, page_to).await
    }

    async fn parse_range(
        &self,
        page_from: i64,
        mut page_to: i64,
    ) -> Result<ParseResult, Box<(ParseResult, CronError)>> {
        let Some(_run) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        let settings = self.settings();
        let host = settings.host.trim().to_string();
        if host.is_empty() {
            return Ok(ParseResult::with_status("conf"));
        }
        if let Err(e) = self.authorize().await {
            tracing::info!("{e}");
            return Err(Box::new((
                ParseResult::with_status(crate::STATUS_WORK_LOGIN),
                e,
            )));
        }
        self.v_page_reported.store(false, Ordering::SeqCst);
        let cookie = settings.cookie.trim().to_string();
        let root = host.trim_end_matches('/');
        let first_html = match self
            .fetch_text(&format!("{root}/new/"), &cookie, &format!("{root}/"))
            .await
        {
            Ok(v) => v,
            Err(e) => return Err(Box::new((ParseResult::default(), e))),
        };
        if !first_html.contains(LOSTFILM_MARK) {
            return Ok(ParseResult::with_status("empty"));
        }
        let mut total_pages = 1;
        for c in PAGE_COUNT.captures_iter(&first_html) {
            total_pages = total_pages.max(go_atoi(&c[1]));
        }
        if page_to <= 0 || page_to > total_pages {
            page_to = total_pages;
        }

        let mut out = ParseResult {
            status: "ok".into(),
            total_pages,
            ..ParseResult::default()
        };
        for page in page_from..=page_to {
            if page > page_from {
                self.ctx.delay(settings.parse_delay).await;
            }
            let preloaded = if page == 1 { &first_html } else { "" };
            let row = match self.parse_page(&host, &cookie, page, preloaded).await {
                Ok(v) => v,
                Err(e) => return Err(Box::new((out, e))),
            };
            out.parsed_pages += 1;
            out.fetched += row.fetched;
            out.added += row.added;
            out.updated += row.updated;
            out.skipped += row.skipped;
            out.failed += row.failed;
            out.from_cache += row.from_cache;
            out.without_mag += row.without_mag;
            tracing::info!(
                "lostfilm: page {page}/{page_to} fetched={} added={} skipped={} failed={} withoutMag={}",
                row.fetched,
                row.added,
                row.skipped,
                row.failed,
                row.without_mag
            );
        }
        tracing::info!(
            "lostfilm: done fetched={} added={} skipped={} failed={}",
            out.fetched,
            out.added,
            out.skipped,
            out.failed
        );
        Ok(out)
    }

    /// Полные сезоны. Разделяет busy-флаг с parse, но, как Go, не проверяет
    /// `disable_trackers`.
    pub async fn parse_season_packs(&self, series: &str) -> Result<String, CronError> {
        let Some(_run) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        let settings = self.settings();
        let host = settings.host.trim().to_string();
        if host.is_empty() {
            return Ok("conf".into());
        }
        let series = series.trim();
        if series.is_empty() {
            return Ok("series required".into());
        }
        if let Err(e) = self.authorize().await {
            tracing::info!("{e}");
            return Err(e);
        }
        self.v_page_reported.store(false, Ordering::SeqCst);
        let root = host.trim_end_matches('/');
        let cookie = settings.cookie.trim();
        let body = self
            .fetch_text(
                &format!("{root}/series/{}/seasons/", series.trim_matches('/')),
                cookie,
                &format!("{root}/"),
            )
            .await?;
        if !body.contains(LOSTFILM_MARK) {
            return Ok("empty".into());
        }
        let (relased, russian_name) = parse_relased_and_name_from_html(&body);
        if relased <= 0 {
            // Расширение: у Go здесь всегда «no relased» (см. `play_season_packs`).
            return self
                .save_play_season_packs(&host, cookie, series, &body)
                .await;
        }
        let original = series.replace('_', " ");
        let name = first_non_empty(&[&russian_name, &original]);
        let mut seen = BTreeSet::new();
        let mut torrents = Vec::new();
        for c in V_LINK.captures_iter(&body) {
            let path = &c[1];
            if !gostr::to_lower(path).contains("e=999") {
                continue;
            }
            let Some(sc) = SEASON_QUERY.captures(path) else {
                continue;
            };
            let season = go_atoi(&sc[1]);
            let v_url = abs_url(&host, path);
            if !seen.insert(v_url.clone()) {
                continue;
            }
            let Ok(magnets) = self.get_magnets_from_v_page(&host, cookie, &v_url).await else {
                continue;
            };
            if magnets.is_empty() {
                continue;
            }
            let now = gotime::format_rfc3339_nano(GoTime::now());
            for magnet in magnets {
                let quality = normalize_quality(&magnet.quality);
                torrents.push(
                    TorrentRecord {
                        tracker_name: TRACKER.into(),
                        types: vec!["serial".into()],
                        url: format!("{v_url}#{quality}"),
                        title: format!(
                            "{name} / {original} / {season} сезон (полный сезон) [{relased}, {quality}]"
                        ),
                        sid: 1,
                        create_time: now.clone(),
                        update_time: now.clone(),
                        name: name.clone(),
                        original_name: original.clone(),
                        relased,
                        magnet: magnet.magnet,
                        size_name: magnet.size_name,
                        ..TorrentRecord::default()
                    }
                    .to_map(),
                );
            }
        }
        if !torrents.is_empty() {
            self.save_torrents(&host, cookie, torrents).await?;
        }
        Ok("ok".into())
    }

    /// Полные сезоны в нынешней разметке (`play_season_packs`): magnet — через
    /// `v_search.php?a=<номер пакета>`, как у серии, по записи на каждое
    /// качество. Адрес записи — открытая страница сезона, а не ссылка `/V/`:
    /// в той — данные учётной записи. Пакетов нет — «no relased», как у Go.
    async fn save_play_season_packs(
        &self,
        host: &str,
        cookie: &str,
        series: &str,
        body: &str,
    ) -> Result<String, CronError> {
        let packs = play_season_packs(body);
        if packs.is_empty() {
            return Ok("no relased".into());
        }
        let (name, original) = play_series_names(body, series);
        let root = host.trim_end_matches('/');
        let slug = series.trim_matches('/');
        let mut torrents = Vec::new();
        for pack in packs {
            let season_url = format!("{root}/series/{slug}/season_{}/", pack.season);
            let Ok(html) = self.fetch_v_page_html(host, cookie, "", &pack.id).await else {
                continue;
            };
            if !html.contains("inner-box--link") {
                self.note_v_page_without_magnets(&season_url);
                continue;
            }
            let Ok(magnets) = self.parse_v_page_quality_links(host, cookie, &html).await else {
                continue;
            };
            let time = gotime::format_rfc3339_nano(pack.released.unwrap_or_else(GoTime::now));
            for magnet in magnets {
                let quality = normalize_quality(&magnet.quality);
                torrents.push(
                    TorrentRecord {
                        tracker_name: TRACKER.into(),
                        types: vec!["serial".into()],
                        url: format!("{season_url}#{quality}"),
                        title: format!(
                            "{name} / {original} / {} сезон (полный сезон) [{}, {quality}]",
                            pack.season, pack.year
                        ),
                        sid: 1,
                        create_time: time.clone(),
                        update_time: time.clone(),
                        name: name.clone(),
                        original_name: original.clone(),
                        relased: pack.year,
                        magnet: magnet.magnet,
                        size_name: magnet.size_name,
                        ..TorrentRecord::default()
                    }
                    .to_map(),
                );
            }
        }
        if !torrents.is_empty() {
            self.save_torrents(host, cookie, torrents).await?;
        }
        Ok("ok".into())
    }

    /// Публичная диагностика дат: намеренно без authorize и busy-флага.
    pub async fn verify_page(&self, series: &str) -> Result<(Vec<VerifyItem>, String), CronError> {
        let settings = self.settings();
        let host = settings.host.trim().to_string();
        if host.is_empty() {
            return Ok((Vec::new(), "conf".into()));
        }
        let root = host.trim_end_matches('/');
        let body = self
            .fetch_text(
                &format!("{root}/new/"),
                settings.cookie.trim(),
                &format!("{root}/"),
            )
            .await?;
        if !body.contains(LOSTFILM_MARK) {
            return Ok((Vec::new(), "empty".into()));
        }
        let mut items = parse_new_page_dates(&body, &host);
        if !series.trim().is_empty() {
            let filter = gostr::to_lower(series.trim()).replace(' ', "_");
            let words = filter.replace('_', " ");
            items.retain(|item| {
                let url = gostr::to_lower(&item.url);
                let title = gostr::to_lower(&item.title);
                url.contains(&filter) || title.contains(&filter) || title.contains(&words)
            });
        }
        Ok((items, "ok".into()))
    }

    /// Статистика по текущему индексу памяти. В отличие от Go здесь нельзя
    /// вызывать `rebuild_indexes`: он заменил бы живой индекс старым дисковым.
    pub fn stats(&self) -> StatsResult {
        let mut out = StatsResult::default();
        let mut with_lostfilm = Vec::new();
        for key in self.ctx.db.sorted_master_keys() {
            let Ok(bucket) = self.ctx.db.open_read_no_cache(&key) else {
                continue;
            };
            let mut found = false;
            for torrent in bucket.values().flatten() {
                if !gostr::equal_fold(&as_string(torrent.get("trackerName")), TRACKER) {
                    continue;
                }
                found = true;
                out.total += 1;
                if !as_string(torrent.get("magnet")).trim().is_empty() {
                    out.with_magnet += 1;
                }
            }
            if found {
                with_lostfilm.push(key.to_string());
            }
        }
        out.without_magnet = out.total - out.with_magnet;
        out.keys_count = with_lostfilm.len();
        if with_lostfilm.len() > 50 {
            out.keys = Some(with_lostfilm[..50].to_vec());
            out.keys_more = with_lostfilm.len() - 50;
        } else if !with_lostfilm.is_empty() {
            out.keys = Some(with_lostfilm);
        }
        out
    }

    async fn parse_page(
        &self,
        host: &str,
        cookie: &str,
        page: i64,
        preloaded: &str,
    ) -> Result<PageCounters, CronError> {
        let root = host.trim_end_matches('/');
        let url = if page > 1 {
            format!("{root}/new/page_{page}")
        } else {
            format!("{root}/new/")
        };
        let body = if preloaded.trim().is_empty() {
            self.fetch_text(&url, cookie, &format!("{root}/")).await?
        } else {
            preloaded.to_string()
        };
        if !body.contains(LOSTFILM_MARK) {
            return Ok(PageCounters::default());
        }
        let normalized = body.replace(['\n', '\r', '\t'], " ");
        let names = build_hor_breaker_name_map(&normalized);
        let mut list = collect_from_episode_links(&normalized, host, &names);
        if list.is_empty() {
            list = collect_from_new_movie(&normalized, host, page);
        }
        if list.is_empty() {
            list = collect_from_hor_breaker(&normalized, host, page);
        }
        list.extend(self.collect_from_movies(&normalized, host, cookie).await?);
        let list = dedupe_list_by_url(list);
        let fetched = list.len();
        let saved = self.save_torrents(host, cookie, list).await?;
        Ok(PageCounters {
            fetched,
            added: saved.added,
            updated: saved.updated,
            skipped: saved.skipped,
            failed: saved.failed,
            from_cache: saved.from_cache,
            without_mag: saved.without_mag,
        })
    }

    async fn collect_from_movies(
        &self,
        body: &str,
        host: &str,
        cookie: &str,
    ) -> Result<Vec<Torrent>, CronError> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for row in body.split(r#"class="hor-breaker dashed""#).skip(1) {
            let path = first_submatch(row, r#"href="/([^"]+)""#);
            let left = first_submatch(row, r#"<div class="left-part">([^<]+)</div>"#)
                .trim()
                .to_string();
            if path.is_empty()
                || !path.starts_with("movies/")
                || !gostr::to_lower(&left).contains(&gostr::to_lower("Фильм"))
            {
                continue;
            }
            let mut name = first_submatch(row, r#"<div class="name-ru">([^<]+)</div>"#)
                .trim()
                .to_string();
            let mut original = first_submatch(row, r#"<div class="name-en">([^<]+)</div>"#)
                .trim()
                .to_string();
            let date = first_submatch(
                row,
                r#"<div class="right-part">(\d{2}\.\d{2}\.\d{4})</div>"#,
            )
            .trim()
            .to_string();
            if name.is_empty() || original.is_empty() || date.is_empty() {
                continue;
            }
            let movie_url = abs_url(host, &format!("/{path}"));
            if !seen.insert(movie_url.clone()) {
                continue;
            }
            let time = parse_date(&date).unwrap_or_else(GoTime::now);
            let relased = gotime::year_at(time, 0);
            let Ok(v_url) = self
                .get_v_url_from_movie_page(host, cookie, &movie_url)
                .await
            else {
                continue;
            };
            if v_url.is_empty() {
                continue;
            }
            let Ok(magnets) = self.get_magnets_from_v_page(host, cookie, &v_url).await else {
                continue;
            };
            if magnets.is_empty() {
                continue;
            }
            name = html_unescape(&name);
            original = html_unescape(&original);
            let now = gotime::format_rfc3339_nano(time);
            for magnet in magnets {
                let quality = normalize_quality(&magnet.quality);
                out.push(
                    TorrentRecord {
                        tracker_name: TRACKER.into(),
                        types: vec!["movie".into()],
                        url: format!("{movie_url}#{quality}"),
                        title: format!("{name} / {original} [Фильм, {relased}, {quality}]"),
                        sid: 1,
                        create_time: now.clone(),
                        update_time: now.clone(),
                        name: name.clone(),
                        original_name: original.clone(),
                        relased,
                        magnet: magnet.magnet,
                        size_name: magnet.size_name,
                        ..TorrentRecord::default()
                    }
                    .to_map(),
                );
            }
        }
        Ok(out)
    }

    async fn save_torrents(
        &self,
        host: &str,
        cookie: &str,
        torrents: Vec<Torrent>,
    ) -> Result<Saved, CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.lostfilm.log,
        );
        let mut saved = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        for mut incoming in torrents {
            let key = name_to_hash(
                &as_string(incoming.get("name")),
                &as_string(incoming.get("originalname")),
            );
            if key.trim().is_empty() || key == ":" {
                saved.skipped += 1;
                continue;
            }
            if !buckets.contains_key(&key) {
                let db = self.ctx.db.clone();
                let load_key = key.clone();
                let bucket = tokio::task::spawn_blocking(move || db.open_draft(&load_key))
                    .await
                    .map_err(|e| CronError::new(e.to_string()))?
                    .map_err(|e| CronError::new(e.to_string()))?;
                buckets.insert(key.clone(), bucket);
            }
            let url = as_string(incoming.get("url")).trim().to_string();
            if url.is_empty() {
                saved.skipped += 1;
                continue;
            }
            let existing = buckets[&key].get(&url).cloned().flatten();
            if as_string(incoming.get("magnet")).trim().is_empty() {
                let cached = existing
                    .as_ref()
                    .filter(|t| !as_string(t.get("magnet")).trim().is_empty());
                if let Some(cached) = cached {
                    copy_field(&mut incoming, cached, "magnet", true);
                    copy_field(&mut incoming, cached, "title", true);
                    copy_field(&mut incoming, cached, "sizeName", false);
                    copy_field(&mut incoming, cached, "name", false);
                    copy_field(&mut incoming, cached, "originalname", false);
                    saved.from_cache += 1;
                } else {
                    let is_movie = ulov_filedb::as_string_slice(incoming.get("types"))
                        .unwrap_or_default()
                        .iter()
                        .any(|v| gostr::equal_fold(v.trim(), "movie"));
                    let magnet = if is_movie {
                        self.get_magnet_for_movie(host, cookie, &url).await?
                    } else {
                        self.get_magnet(host, cookie, &url).await?
                    };
                    if magnet.magnet.trim().is_empty() {
                        saved.failed += 1;
                        saved.without_mag += 1;
                        continue;
                    }
                    incoming.insert("magnet".into(), Value::from(magnet.magnet));
                    incoming.insert("sizeName".into(), Value::from(magnet.size_name));
                    if !magnet.quality.trim().is_empty() {
                        let quality = normalize_quality(&magnet.quality);
                        let mut title = as_string(incoming.get("title")).trim().to_string();
                        if title.ends_with(']') {
                            title.pop();
                            title.push_str(", ");
                            title.push_str(&quality);
                            title.push(']');
                        } else {
                            title.push_str(" [");
                            title.push_str(&quality);
                            title.push(']');
                        }
                        incoming.insert("title".into(), Value::from(title));
                    }
                }
            }
            let result = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            if !result.changed {
                saved.skipped += 1;
                continue;
            }
            let when = result
                .torrent
                .as_deref()
                .map(file_time)
                .unwrap_or_else(GoTime::now);
            buckets
                .get_mut(&key)
                .expect("loaded bucket")
                .insert(url.clone(), result.torrent);
            changed.insert(key, when);
            let title = as_string(incoming.get("title"));
            if result.is_new {
                plog.added(&url, &title);
                saved.added += 1;
            } else {
                plog.updated(&url, &title);
                saved.updated += 1;
            }
        }
        let db = self.ctx.db.clone();
        tokio::task::spawn_blocking(move || {
            for (key, when) in changed {
                if let Some(bucket) = buckets.remove(&key) {
                    db.save_draft(&key, bucket, when);
                }
            }
        })
        .await
        .map_err(|e| CronError::new(e.to_string()))?;
        Ok(saved)
    }

    async fn get_magnet(
        &self,
        host: &str,
        cookie: &str,
        episode_url: &str,
    ) -> Result<MagnetQuality, CronError> {
        let body = self
            .fetch_text(
                episode_url,
                cookie,
                &format!("{}/", host.trim_end_matches('/')),
            )
            .await?;
        if body.is_empty() {
            return Ok(MagnetQuality::default());
        }
        let mut id = first_submatch(&body, r#"PlayEpisode\s*\(\s*['"](\d{6,})['"]"#);
        if id.is_empty()
            && let Some(c) = PLAY_EPISODE_THREE.captures(&body)
        {
            id = format!("{}{:03}{:03}", &c[1], go_atoi(&c[2]), go_atoi(&c[3]));
        }
        if id.is_empty() {
            return Ok(MagnetQuality::default());
        }
        let html = self.fetch_v_page_html(host, cookie, "", &id).await?;
        if !html.contains("inner-box--link") {
            self.note_v_page_without_magnets(episode_url);
            return Ok(MagnetQuality::default());
        }
        let list = self.parse_v_page_quality_links(host, cookie, &html).await?;
        Ok(list.into_iter().next().unwrap_or_default())
    }

    async fn get_magnets_from_v_page(
        &self,
        host: &str,
        cookie: &str,
        v_page_url: &str,
    ) -> Result<Vec<MagnetQuality>, CronError> {
        let html = self.fetch_v_page_html(host, cookie, v_page_url, "").await?;
        if !html.contains("inner-box--link") {
            self.note_v_page_without_magnets(v_page_url);
            return Ok(Vec::new());
        }
        self.parse_v_page_quality_links(host, cookie, &html).await
    }

    async fn get_magnet_for_movie(
        &self,
        host: &str,
        cookie: &str,
        movie_url: &str,
    ) -> Result<MagnetQuality, CronError> {
        let url = self
            .get_v_url_from_movie_page(host, cookie, movie_url)
            .await?;
        if url.is_empty() {
            return Ok(MagnetQuality::default());
        }
        let list = self.get_magnets_from_v_page(host, cookie, &url).await?;
        Ok(list.into_iter().next().unwrap_or_default())
    }

    async fn get_v_url_from_movie_page(
        &self,
        host: &str,
        cookie: &str,
        movie_url: &str,
    ) -> Result<String, CronError> {
        let body = self
            .fetch_text(
                movie_url,
                cookie,
                &format!("{}/", host.trim_end_matches('/')),
            )
            .await?;
        if body.is_empty() {
            return Ok(String::new());
        }
        let direct = first_submatch(&body, r#"href="(/V/\?[^"]+)""#);
        if !direct.is_empty() {
            return Ok(abs_url(host, &direct));
        }
        let mut id = first_submatch(&body, r#"Play(?:Movie|Episode)\s*\(\s*['"](\d{6,})['"]"#);
        if id.is_empty()
            && let Some(c) = PLAY_THREE.captures(&body)
        {
            id = format!("{}{:03}{:03}", &c[1], go_atoi(&c[2]), go_atoi(&c[3]));
        }
        if id.is_empty() {
            id = first_submatch(&body, r#"Play(?:Movie|Episode)\s*\(\s*['"]?(\d+)['"]?"#);
        }
        if id.is_empty() {
            return Ok(String::new());
        }
        let root = host.trim_end_matches('/');
        let search = self
            .fetch_text(
                &format!("{root}/v_search.php?a={id}"),
                cookie,
                &format!("{root}/"),
            )
            .await?;
        if search.is_empty() {
            return Ok(String::new());
        }
        let mut path = first_submatch(
            &search,
            r#"(?:content="[^"]*url\s*=\s*|location\.replace\s*\(\s*["'])([^"']+)"#,
        )
        .trim()
        .to_string();
        if path.is_empty() {
            path = first_submatch(&search, r#"href="(/V/\?[^"]+)""#);
        }
        Ok(abs_url(host, &path))
    }

    async fn fetch_v_page_html(
        &self,
        host: &str,
        cookie: &str,
        v_page_url: &str,
        episode_id: &str,
    ) -> Result<String, CronError> {
        let root = host.trim_end_matches('/');
        let first = if !episode_id.is_empty() {
            self.fetch_text(
                &format!("{root}/v_search.php?a={episode_id}"),
                cookie,
                &format!("{root}/"),
            )
            .await?
        } else if !v_page_url.is_empty() {
            self.fetch_text(&abs_url(host, v_page_url), cookie, &format!("{root}/"))
                .await?
        } else {
            String::new()
        };
        if first.is_empty() || first.contains("inner-box--link") {
            return Ok(first);
        }
        let mut path = first_submatch(
            &first,
            r#"(?:content="[^"]*url\s*=\s*|location\.replace\s*\(\s*["'])([^"']+)"#,
        )
        .trim()
        .to_string();
        if path.is_empty() {
            path = first_submatch(&first, r#"href="(/V/\?[^"]+)""#)
                .trim()
                .to_string();
        }
        if path.is_empty() {
            return Ok(first);
        }
        self.fetch_text(&abs_url(host, &path), cookie, &format!("{root}/"))
            .await
    }

    async fn parse_v_page_quality_links(
        &self,
        host: &str,
        cookie: &str,
        html: &str,
    ) -> Result<Vec<MagnetQuality>, CronError> {
        if !html.contains("inner-box--link") {
            return Ok(Vec::new());
        }
        let flat = html.replace(['\n', '\r', '\t'], " ");
        let mut out = Vec::new();
        for c in INNER_LINK.captures_iter(&flat) {
            let text = c[2].trim();
            let mut quality = first_submatch(text, r"(2160p|2060p|1440p|1080p|720p)");
            if quality.is_empty() {
                quality = first_submatch(text, r"\b(1080|720)\b");
            }
            if quality.is_empty() && gostr::to_lower(text).contains("mp4") {
                quality = "720p".into();
            }
            if quality.is_empty() && QUALITY_SD.is_match(text) {
                quality = "SD".into();
            }
            if quality.is_empty() {
                continue;
            }
            let Ok(data) = self
                .fetch_bytes(&c[1], cookie, &format!("{}/", host.trim_end_matches('/')))
                .await
            else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            // Без трекеров — осознанное отличие от Go (`TorrentBytesToMagnet`).
            // В анонсе `.torrent` (`bt.tracktor.in/tracker.php/<ключ>/announce`
            // и зеркала) — личный ключ учётной записи, один на все раздачи
            // (живой прогон 2026-12-22), и через поиск и `/sync` он ушёл бы
            // всем клиентам, как у toloka и animelayer.
            let Ok(magnet) = torrent_to_magnet_no_trackers(&data) else {
                continue;
            };
            if magnet.is_empty() {
                continue;
            }
            out.push(MagnetQuality {
                magnet,
                quality: normalize_quality(&quality),
                size_name: torrent_bytes_to_size_name(&data),
            });
        }
        Ok(out)
    }

    /// Cookie должен содержать хотя бы одну пару, а главная не должна явно
    /// показывать гостевую панель. Ошибка probe не доказывает отказ сессии.
    async fn authorize(&self) -> Result<(), CronError> {
        let settings = self.settings();
        if !has_auth_cookie(&settings.cookie) {
            return Err(CronError::not_authorized(
                "lostfilm: no session cookie configured (lf_session/lf_udv/PHPSESSID — see the tracker docs)",
            ));
        }
        // Go не обрезает пробелы у host в probe, только завершающие `/`.
        let host = settings.host.trim_end_matches('/');
        let body = match self
            .fetch_text(&format!("{host}/"), &settings.cookie, "")
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::info!("lostfilm: authorization probe could not run ({e}) — continuing");
                return Ok(());
            }
        };
        if looks_logged_out(&body) {
            return Err(CronError::not_authorized(format!(
                "lostfilm: the configured cookie is refused — {host} serves the guest account pane"
            )));
        }
        Ok(())
    }

    fn note_v_page_without_magnets(&self, url: &str) {
        if self.v_page_reported.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!(
            "lostfilm: {url} carries no magnet links — either the episode has none or the session was refused (authorize() passed before this run, so the episode is the likelier reading); further episodes this run are not reported individually"
        );
    }

    async fn fetch_text(
        &self,
        url: &str,
        cookie: &str,
        referer: &str,
    ) -> Result<String, CronError> {
        self.fetch_bytes(url, cookie, referer)
            .await
            .map(|b| go_lossy_utf8(&b).into_owned())
    }

    async fn fetch_bytes(
        &self,
        url: &str,
        cookie: &str,
        _referer: &str,
    ) -> Result<Vec<u8>, CronError> {
        // Сохранённая странность Go: параметр referer есть во всех вызовах,
        // но fetchBytes его не передаёт в Fetcher.Download.
        let mut settings = self.settings();
        if !cookie.is_empty() {
            settings.cookie = cookie.to_string();
        }
        let result = self
            .ctx
            .fetcher
            .get(url, &settings)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&result.status) {
            return Err(CronError::new(format!(
                "lostfilm: {url} answered HTTP {}",
                result.status
            )));
        }
        Ok(result.body)
    }
}

/// Ответы пяти обработчиков с теми же HTTP-кодами и JSON-формами, что у Go.
pub fn parse_reply(res: Result<ParseResult, Box<(ParseResult, CronError)>>) -> Reply {
    match res {
        Ok(v) => Reply::ok(serde_json::to_value(v).expect("serialize lostfilm result")),
        Err(error) => {
            let (v, e) = *error;
            Reply::error(&e, &v.status)
        }
    }
}

pub fn season_packs_reply(res: Result<String, CronError>) -> Reply {
    match res {
        Ok(status) => Reply::ok(json!({"status": status})),
        Err(e) => Reply::error(&e, ""),
    }
}

pub fn verify_reply(res: Result<(Vec<VerifyItem>, String), CronError>) -> Reply {
    match res {
        Err(e) => Reply::error(&e, ""),
        Ok((_, status)) if status != "ok" => Reply::ok(json!({"error": status})),
        Ok((items, _)) => Reply::ok(json!({"ok": true, "count": items.len(), "items": items})),
    }
}

pub fn stats_reply(stats: StatsResult) -> Reply {
    Reply::ok(serde_json::to_value(stats).expect("serialize lostfilm stats"))
}

/// Форма cookie: хотя бы одна непустая `name=value` пара.
pub fn has_auth_cookie(cookie: &str) -> bool {
    cookie.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        !name.trim().is_empty() && !value.trim().is_empty()
    })
}

/// Гостевые markers должны находиться внутри первых 600 байт после
/// `class="user-pane"`, а не где-нибудь в footer.
pub fn looks_logged_out(body: &str) -> bool {
    let Some(start) = body.find(r#"class="user-pane""#) else {
        return false;
    };
    let bytes = &body.as_bytes()[start..];
    let pane = go_lossy_utf8(&bytes[..bytes.len().min(600)]);
    pane.contains(r#"href="/login""#) && pane.contains(r#"href="/reg""#)
}

pub fn collect_from_episode_links(
    body: &str,
    host: &str,
    name_map: &BTreeMap<String, (String, String)>,
) -> Vec<Torrent> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for c in EPISODE_LINK.captures_iter(body) {
        let path = c[1].trim().trim_start_matches('/').to_string();
        let series = c[2].trim();
        if series.is_empty() || seen.contains(&path) {
            continue;
        }
        let Some(season) = SEASON_INFO.captures(&c[5]) else {
            continue;
        };
        let Some(date) = DATE.captures_iter(&c[5]).last() else {
            continue;
        };
        seen.insert(path.clone());
        let time = parse_date(&date[1]).unwrap_or_else(GoTime::now);
        let relased = gotime::year_at(time, 0);
        let info = format!("{} сезон {} серия", season[1].trim(), season[2].trim());
        let mut original = series.replace('_', " ");
        let mut name = original.clone();
        let full = path.trim_end_matches('/');
        if let Some(pair) = name_map
            .get(full)
            .or_else(|| name_map.get(&format!("series/{series}")))
        {
            name.clone_from(&pair.0);
            original.clone_from(&pair.1);
        }
        let now = gotime::format_rfc3339_nano(time);
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: vec!["serial".into()],
                url: abs_url(host, &format!("/{path}")),
                title: format!("{name} / {original} / {info} [{relased}]"),
                sid: 1,
                create_time: now.clone(),
                update_time: now,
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

pub fn collect_from_new_movie(body: &str, host: &str, page: i64) -> Vec<Torrent> {
    let mut out = Vec::new();
    for c in NEW_MOVIE.captures_iter(body) {
        let path = c[1].trim().trim_start_matches('/').to_string();
        if path.is_empty() || !path.starts_with("series/") {
            continue;
        }
        let Some(title) = INLINE_TITLE.captures(&c[3]) else {
            continue;
        };
        let date = INLINE_DATE.captures_iter(&c[3]).last();
        if date.is_none() && page != 1 {
            continue;
        }
        let time = date
            .and_then(|m| parse_date(&m[1]))
            .unwrap_or_else(GoTime::now);
        let relased = gotime::year_at(time, 0);
        let series = first_submatch(&path, r"series/([^/]+)(?:/|$)");
        if series.is_empty() {
            continue;
        }
        let original = series.replace('_', " ");
        let decoded = html_unescape(c[2].trim());
        let name = first_non_empty(&[&shorten_series_name(&decoded), &original]);
        let info = html_unescape(title[1].trim());
        let now = gotime::format_rfc3339_nano(time);
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: vec!["serial".into()],
                url: abs_url(host, &format!("/{path}")),
                title: format!("{name} / {original} / {info} [{relased}]"),
                sid: 1,
                create_time: now.clone(),
                update_time: now,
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

pub fn collect_from_hor_breaker(body: &str, host: &str, page: i64) -> Vec<Torrent> {
    let mut out = Vec::new();
    for row in body.split(r#"class="hor-breaker dashed""#).skip(1) {
        let path = first_submatch(row, r#"href="/([^"]+)""#);
        let info = first_submatch(row, r#"<div class="left-part">([^<]+)</div>"#)
            .trim()
            .to_string();
        let name = first_submatch(row, r#"<div class="name-ru">([^<]+)</div>"#)
            .trim()
            .to_string();
        let original = first_submatch(row, r#"<div class="name-en">([^<]+)</div>"#)
            .trim()
            .to_string();
        let date = first_submatch(
            row,
            r#"<div class="right-part">(\d{2}\.\d{2}\.\d{4})</div>"#,
        )
        .trim()
        .to_string();
        if path.is_empty()
            || !path.starts_with("series/")
            || name.is_empty()
            || original.is_empty()
            || info.is_empty()
        {
            continue;
        }
        let parsed = parse_date(&date);
        if parsed.is_none() && page != 1 {
            continue;
        }
        let time = parsed.unwrap_or_else(GoTime::now);
        let relased = gotime::year_at(time, 0);
        let name = html_unescape(&name);
        let original = html_unescape(&original);
        let now = gotime::format_rfc3339_nano(time);
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: vec!["serial".into()],
                url: abs_url(host, &format!("/{path}")),
                title: format!("{name} / {original} / {info} [{relased}]"),
                sid: 1,
                create_time: now.clone(),
                update_time: now,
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

pub fn build_hor_breaker_name_map(body: &str) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    for row in body.split(r#"class="hor-breaker dashed""#).skip(1) {
        let path = first_submatch(row, r#"href="/([^"]+)""#).trim().to_string();
        let name =
            html_unescape(first_submatch(row, r#"<div class="name-ru">([^<]+)</div>"#).trim());
        let original =
            html_unescape(first_submatch(row, r#"<div class="name-en">([^<]+)</div>"#).trim());
        if path.is_empty() || !path.starts_with("series/") || name.is_empty() || original.is_empty()
        {
            continue;
        }
        out.entry(path.trim_end_matches('/').to_string())
            .or_insert_with(|| (name.clone(), original.clone()));
        if let Some(c) = SERIES_KEY.captures(&path) {
            out.entry(format!("series/{}", c[1].trim_end_matches('/')))
                .or_insert_with(|| (name.clone(), original.clone()));
        }
    }
    out
}

/// Go возвращает здесь значения map в случайном порядке. Rust сознательно
/// использует BTreeMap: порядок VerifyPage, magnet-запросов и журнала стабилен.
pub fn dedupe_list_by_url(list: Vec<Torrent>) -> Vec<Torrent> {
    let mut by_url: BTreeMap<String, Torrent> = BTreeMap::new();
    for torrent in list {
        let url = as_string(torrent.get("url")).trim().to_string();
        if url.is_empty() {
            continue;
        }
        let Some(old) = by_url.get(&url) else {
            by_url.insert(url, torrent);
            continue;
        };
        if has_ru_name(&torrent) && !has_ru_name(old) {
            by_url.insert(url, torrent);
        }
    }
    by_url.into_values().collect()
}

fn has_ru_name(torrent: &Torrent) -> bool {
    let name = as_string(torrent.get("name"));
    let original = as_string(torrent.get("originalname"));
    !name.trim().is_empty()
        && !original.trim().is_empty()
        && !gostr::equal_fold(name.trim(), original.trim())
}

pub fn parse_relased_and_name_from_html(body: &str) -> (i64, String) {
    let year = first_submatch(
        body,
        r#"itemprop="dateCreated"\s+content="(\d{4})-\d{2}-\d{2}""#,
    );
    if year.is_empty() {
        return (0, String::new());
    }
    let mut russian = first_submatch(body, r#"<meta\s+property="og:title"\s+content="([^"]+)""#)
        .trim()
        .to_string();
    if russian.is_empty() {
        russian = first_submatch(body, r"<title>([^<]+?)\.?\s*[–-]\s*LostFilm")
            .trim()
            .to_string();
    }
    (
        go_atoi(&year),
        shorten_series_name(&html_unescape(&russian)),
    )
}

/// Полный сезон на `/series/<slug>/seasons/` в разметке сайта с конца 2026
/// года, где нет ни `dateCreated`, ни `og:title`, ни ссылок `/V/?…e=999`, и
/// Go-шный `ParseSeasonPacks` отвечает «no relased».
#[derive(Debug, Clone, PartialEq)]
pub struct PlaySeasonPack {
    pub season: i64,
    /// Номер пакета для `v_search.php`: сериал, сезон из трёх цифр и `999`.
    pub id: String,
    /// «Год:» блока, иначе год последней даты выхода, иначе 0.
    pub year: i64,
    /// Самая поздняя дата выхода серии сезона (`data-released`, русская).
    pub released: Option<GoTime>,
}

/// Блоки `serie-block` с заголовком «N сезон» и кнопкой
/// `PlayEpisode('<сериал><NNN>999')` того же сезона: у сезона, который ещё
/// идёт, кнопки нет. Комментарии HTML вырезаются — в них старая кнопка из трёх
/// частей. Повтор номера пакета пропускается.
pub fn play_season_packs(body: &str) -> Vec<PlaySeasonPack> {
    let body = re(r"(?s)<!--.*?-->").replace_all(body, "");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for block in body.split(r#"class="serie-block""#).skip(1) {
        let heading = first_submatch(block, r"<h2>\s*(\d+)\s*сезон\s*</h2>");
        if heading.is_empty() {
            continue;
        }
        let season = go_atoi(&heading);
        let Some(id) = re(r"PlayEpisode\(\s*'(\d{7,})'\s*\)")
            .captures_iter(block)
            .map(|c| c[1].to_string())
            .find(|id| id.ends_with("999") && go_atoi(&id[id.len() - 6..id.len() - 3]) == season)
        else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let released = re(r#"data-released="(\d{2}\.\d{2}\.\d{4})""#)
            .captures_iter(block)
            .filter_map(|c| parse_date(&c[1]))
            .max();
        let year = first_submatch(block, r"Год:\s*(\d{4})");
        let year = if year.is_empty() {
            released.map_or(0, |t| gotime::year_at(t, 0))
        } else {
            go_atoi(&year)
        };
        out.push(PlaySeasonPack {
            season,
            id,
            year,
            released,
        });
    }
    out
}

/// Имя и оригинал для [`play_season_packs`]: `itemprop="name"` (иначе
/// `<title>`, как у Go) и `itemprop="alternativeHeadline"` (иначе сериал из
/// адреса с пробелами вместо `_`).
pub fn play_series_names(body: &str, series: &str) -> (String, String) {
    let body = re(r"(?s)<!--.*?-->").replace_all(body, "");
    let field = |pattern: &str| {
        html_unescape(first_submatch(&body, pattern).trim())
            .trim()
            .to_string()
    };
    let original = first_non_empty(&[
        &field(r#"itemprop="alternativeHeadline"[^>]*>([^<]+)<"#),
        &series.trim_matches('/').replace('_', " "),
    ]);
    let title = shorten_series_name(&html_unescape(
        first_submatch(&body, r"<title>([^<]+?)\.?\s*[–-]\s*LostFilm").trim(),
    ));
    let name = first_non_empty(&[
        &field(r#"itemprop="name"[^>]*>([^<]+)<"#),
        &title,
        &original,
    ]);
    (name, original)
}

pub fn parse_new_page_dates(body: &str, host: &str) -> Vec<VerifyItem> {
    let names = build_hor_breaker_name_map(body);
    let mut list = collect_from_episode_links(body, host, &names);
    list.extend(collect_from_new_movie(body, host, 1));
    list.extend(collect_from_hor_breaker(body, host, 1));
    dedupe_list_by_url(list)
        .into_iter()
        .map(|torrent| {
            let time = file_time(&torrent);
            let iso = gotime::format_rfc3339_nano(time);
            VerifyItem {
                title: as_string(torrent.get("title")).into_owned(),
                date_str: iso_date_to_go_date(&iso),
                relased: ulov_filedb::as_int(torrent.get("relased")),
                url: as_string(torrent.get("url")).into_owned(),
                source: source_of_verify_item(&as_string(torrent.get("url"))),
            }
        })
        .collect()
}

pub fn source_of_verify_item(url: &str) -> String {
    if url.contains("/season_") && url.contains("/episode_") {
        "episode_links".into()
    } else {
        "hor-breaker".into()
    }
}

pub fn normalize_quality(quality: &str) -> String {
    let q = gostr::to_lower(quality.trim());
    match q.as_str() {
        "1080" => "1080p".into(),
        "720" => "720p".into(),
        "sd" => "SD".into(),
        "mp4" => "720p".into(),
        _ if re(r"^\d{3,4}p$").is_match(&q) => q,
        _ => quality.to_string(),
    }
}

pub fn shorten_series_name(title: &str) -> String {
    let mut s = title.trim().to_string();
    if s.is_empty() {
        return s;
    }
    if let Some(pos) = gostr::to_lower(&s).find(". сериал") {
        s = s[..pos].trim().to_string();
        if let Some(p) = s.find(" (") {
            s = s[..p].trim().to_string();
        }
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(c) =
        re(r"^(.+?)\s*/\s*[^/]+?\s*/\s*\d+\s*сезон\s*\d+\s*серия\s*\[\d{4}(?:,[^\]]*)?\]\s*$")
            .captures(&s)
    {
        let first = c[1].trim().to_string();
        if !first.is_empty() {
            return first;
        }
    }
    if let Some(p) = s.find(" (") {
        s = s[..p].trim().to_string();
    }
    if s.len() > 200 {
        // Go обрезает байты. Если граница попала внутрь UTF-8, encoding/json
        // затем заменяет испорченный хвост на U+FFFD; go_lossy_utf8 делает то
        // же уже здесь, поскольку Rust String обязан быть валидным UTF-8.
        s = go_lossy_utf8(&s.as_bytes()[..200]).trim().to_string();
    }
    s
}

pub fn parse_date(value: &str) -> Option<GoTime> {
    let value = value.trim();
    let b = value.as_bytes();
    if b.len() != 10
        || b[2] != b'.'
        || b[5] != b'.'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 2 | 5) || c.is_ascii_digit())
    {
        return None;
    }
    // `parseDate` возвращает нулевое время и на ошибку, и на «01.01.0001»:
    // вызывающие проверяют `IsZero`, так что оба случая — `None`.
    gotime::parse_space_datetime(&format!(
        "{}-{}-{} 00:00:00",
        &value[6..10],
        &value[3..5],
        &value[..2]
    ))
    .filter(|t| !t.is_zero())
}

/// `fileTime`: `updateTime`, затем `createTime` по макетам RFC 3339 (все
/// четыре макета Go требуют зону: время без неё пропускается), иначе сейчас.
fn file_time(torrent: &Torrent) -> GoTime {
    for field in ["updateTime", "createTime"] {
        let value = as_string(torrent.get(field));
        if let Some((time, _)) = gotime::parse_rfc3339_zoned(value.trim()) {
            return time;
        }
    }
    GoTime::now()
}

fn iso_date_to_go_date(iso: &str) -> String {
    if iso.len() >= 10 {
        format!("{}.{}.{}", &iso[8..10], &iso[5..7], &iso[..4])
    } else {
        String::new()
    }
}

pub fn abs_url(host: &str, reference: &str) -> String {
    let reference = reference.trim();
    if reference.is_empty() {
        return String::new();
    }
    if reference.starts_with("http://") || reference.starts_with("https://") {
        return reference.to_string();
    }
    if let Some(absolute) = abs_url_with_scheme(reference) {
        return absolute;
    }
    let base = format!("{}/", host.trim_end_matches('/'));
    let base = split_url_base(&base);
    let base_path = escape_url_path(base.path);
    let reference = split_url_reference(reference);

    // net/url treats exactly two leading slashes as an authority. Three or
    // more are an absolute path, and an empty authority ("//") falls back to
    // the base URL rather than replacing its host.
    if let Some(network_path) = reference.path.strip_prefix("//")
        && !network_path.starts_with('/')
    {
        let (authority, path) = network_path
            .split_once('/')
            .map_or((network_path, ""), |(authority, _path)| {
                (authority, &network_path[authority.len()..])
            });
        if !authority.is_empty() {
            let path = resolve_url_path(&escape_url_path(path), "");
            return format_resolved_url(
                base.scheme,
                Some(authority),
                &path,
                reference.query,
                reference.fragment,
            );
        }

        return format_resolved_url(
            base.scheme,
            base.authority,
            &resolve_url_path(&base_path, ""),
            reference.query.or(base.query),
            reference.fragment,
        );
    }

    // Пустой путь ссылки — путь базы, но тоже через resolvePath: у хоста без
    // схемы («h.test/») Go ставит `/` в начало.
    let path = resolve_url_path(&base_path, &escape_url_path(reference.path));
    format_resolved_url(
        base.scheme,
        base.authority,
        &path,
        reference.query.or(if reference.path.is_empty() {
            base.query
        } else {
            None
        }),
        reference.fragment,
    )
}

/// Ссылка со своей схемой (`getScheme` из net/url: буква, затем буквы,
/// цифры, `+`, `-`, `.` до `:`). `ResolveReference` берёт её целиком: схема в
/// нижнем регистре, путь — через resolvePath, без пути после схемы — opaque как
/// есть. `None` — схемы нет, ссылка разрешается от хоста.
fn abs_url_with_scheme(reference: &str) -> Option<String> {
    let (before_fragment, fragment) = reference
        .split_once('#')
        .map_or((reference, None), |(value, fragment)| {
            (value, (!fragment.is_empty()).then_some(fragment))
        });
    let colon = before_fragment.find(':')?;
    let scheme = &before_fragment[..colon];
    let mut bytes = scheme.bytes();
    if !bytes.next()?.is_ascii_alphabetic()
        || !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let rest = &before_fragment[colon + 1..];
    let (rest, query) = if rest.ends_with('?') && rest.matches('?').count() == 1 {
        (&rest[..rest.len() - 1], Some(""))
    } else {
        rest.split_once('?')
            .map_or((rest, None), |(rest, query)| (rest, Some(query)))
    };
    let scheme = scheme.to_ascii_lowercase();
    let mut out = String::new();
    if !rest.starts_with('/') {
        out.push_str(&scheme);
        out.push(':');
        out.push_str(rest);
    } else if let Some(network) = rest.strip_prefix("//") {
        let (authority, path) = network
            .find('/')
            .map_or((network, ""), |i| (&network[..i], &network[i..]));
        out.push_str(&scheme);
        out.push_str("://");
        out.push_str(&escape_url_authority(authority));
        out.push_str(&resolve_url_path(&escape_url_path(path), ""));
    } else {
        out.push_str(&scheme);
        out.push(':');
        out.push_str(&resolve_url_path(&escape_url_path(rest), ""));
    }
    if let Some(query) = query {
        out.push('?');
        out.push_str(query);
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(&escape_url_fragment(fragment));
    }
    Some(out)
}

#[derive(Clone, Copy)]
struct UrlReference<'a> {
    path: &'a str,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

#[derive(Clone, Copy)]
struct UrlBase<'a> {
    scheme: Option<&'a str>,
    authority: Option<&'a str>,
    path: &'a str,
    query: Option<&'a str>,
}

fn split_url_reference(value: &str) -> UrlReference<'_> {
    let (before_fragment, fragment) = value
        .split_once('#')
        .map_or((value, None), |(value, fragment)| {
            (value, (!fragment.is_empty()).then_some(fragment))
        });
    let (path, query) = before_fragment
        .split_once('?')
        .map_or((before_fragment, None), |(path, query)| (path, Some(query)));
    UrlReference {
        path,
        query,
        fragment,
    }
}

fn split_url_base(value: &str) -> UrlBase<'_> {
    let parsed = split_url_reference(value);
    let Some((scheme, remainder)) = parsed.path.split_once("://") else {
        return UrlBase {
            scheme: None,
            authority: None,
            path: parsed.path,
            query: parsed.query,
        };
    };
    let (authority, path) = remainder
        .split_once('/')
        .map_or((remainder, ""), |(authority, _path)| {
            (authority, &remainder[authority.len()..])
        });
    UrlBase {
        scheme: Some(scheme),
        authority: Some(authority),
        path,
        query: parsed.query,
    }
}

fn format_resolved_url(
    scheme: Option<&str>,
    authority: Option<&str>,
    path: &str,
    query: Option<&str>,
    fragment: Option<&str>,
) -> String {
    let mut result = String::new();
    if let Some(scheme) = scheme {
        result.push_str(&scheme.to_ascii_lowercase());
        result.push(':');
    }
    if let Some(authority) = authority {
        result.push_str("//");
        result.push_str(&escape_url_authority(authority));
    }
    result.push_str(path);
    if let Some(query) = query {
        result.push('?');
        result.push_str(query);
    }
    if let Some(fragment) = fragment {
        result.push('#');
        result.push_str(&escape_url_fragment(fragment));
    }
    result
}

fn resolve_url_path(base: &str, reference: &str) -> String {
    let full = if reference.is_empty() {
        base.to_string()
    } else if reference.starts_with('/') {
        reference.to_string()
    } else {
        let directory_end = base.rfind('/').map_or(0, |index| index + 1);
        format!("{}{reference}", &base[..directory_end])
    };
    if full.is_empty() {
        return String::new();
    }

    // This is net/url.resolvePath's dot-segment algorithm. In particular it
    // deliberately keeps repeated slashes and only recognizes literal dots;
    // percent-encoded dots remain ordinary path segments.
    let mut destination = String::from('/');
    let mut first = true;
    let mut remaining = full.as_str();
    let last_element;
    loop {
        let (element, rest, found) = remaining
            .split_once('/')
            .map_or((remaining, "", false), |(element, rest)| {
                (element, rest, true)
            });
        if element == "." {
            first = false;
        } else if element == ".." {
            let current = &destination[1..];
            if let Some(index) = current.rfind('/') {
                destination.truncate(index + 1);
            } else {
                destination.truncate(1);
                first = true;
            }
        } else {
            if !first {
                destination.push('/');
            }
            destination.push_str(element);
            first = false;
        }
        if !found {
            last_element = element;
            break;
        }
        remaining = rest;
    }
    if last_element == "." || last_element == ".." {
        destination.push('/');
    }
    if destination.as_bytes().get(1) == Some(&b'/') {
        destination.remove(0);
    }
    destination
}

fn escape_url_path(value: &str) -> String {
    escape_url_component(value, |byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'/'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'['
                    | b']'
            )
    })
}

fn escape_url_fragment(value: &str) -> String {
    escape_url_component(value, |byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'/'
                    | b'?'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'['
                    | b']'
            )
    })
}

fn escape_url_authority(value: &str) -> String {
    escape_url_component(value, |byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'"'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b'-'
                    | b'.'
                    | b':'
                    | b';'
                    | b'<'
                    | b'='
                    | b'>'
                    | b'@'
                    | b'['
                    | b']'
                    | b'_'
                    | b'~'
            )
    })
}

fn escape_url_component(value: &str, allowed: impl Fn(u8) -> bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = value.as_bytes();
    let mut escaped = String::with_capacity(value.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%'
            && bytes.get(index + 1).is_some_and(u8::is_ascii_hexdigit)
            && bytes.get(index + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            escaped.push('%');
            escaped.push(bytes[index + 1] as char);
            escaped.push(bytes[index + 2] as char);
            index += 3;
        } else if allowed(byte) {
            escaped.push(byte as char);
            index += 1;
        } else {
            escaped.push('%');
            escaped.push(HEX[(byte >> 4) as usize] as char);
            escaped.push(HEX[(byte & 0x0f) as usize] as char);
            index += 1;
        }
    }
    escaped
}

/// `firstNonEmpty`: первое значение, непустое после обрезки, — обрезанным.
fn first_non_empty(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn first_submatch(value: &str, pattern: &str) -> String {
    re(pattern)
        .captures(value)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

fn copy_field(incoming: &mut Torrent, cached: &Torrent, field: &str, always: bool) {
    let Some(value) = cached.get(field) else {
        if always {
            incoming.insert(field.into(), Value::Null);
        }
        return;
    };
    if always || !as_string(Some(value)).trim().is_empty() {
        incoming.insert(field.into(), value.clone());
    }
}

fn go_atoi(value: &str) -> i64 {
    let value = value.trim();
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    let mut number = 0i128;
    for digit in digits.bytes() {
        number = number
            .saturating_mul(10)
            .saturating_add(i128::from(digit - b'0'));
    }
    if negative {
        (-number).max(i128::from(i64::MIN)) as i64
    } else {
        number.min(i128::from(i64::MAX)) as i64
    }
}

pub fn torrent_bytes_to_size_name(data: &[u8]) -> String {
    let size = torrent_total_size(data);
    if size <= 0 {
        return String::new();
    }
    const SUFFIX: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = size as f64;
    let mut i = 0;
    while i < SUFFIX.len() - 1 && value >= 1024.0 {
        value /= 1024.0;
        i += 1;
    }
    format!("{value:.2} {}", SUFFIX[i])
}

/// `torrentTotalSize`: сумма `length` в словаре `info` и в словарях его
/// `files` (вложенные `files` тоже), с переполнением, как `int64` в Go. Любая
/// ошибка разбора внутри `info` — 0; оборванный конец списка или словаря —
/// не ошибка. Обход без рекурсии: у Go стек горутины растёт, а стек потока
/// здесь переполнился бы на `.torrent` с глубокой вложенностью.
pub fn torrent_total_size(data: &[u8]) -> i64 {
    let mut parser = Bencode { data, at: 0 };
    if parser.take() != Some(b'd') {
        return 0;
    }
    while parser.peek().is_some() && parser.peek() != Some(b'e') {
        let Some(key) = parser.bytes() else { return 0 };
        if key == b"info" {
            return parser.walk_dict().unwrap_or(0);
        }
        if parser.skip().is_none() {
            return 0;
        }
    }
    0
}

struct Bencode<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bencode<'a> {
    fn peek(&self) -> Option<u8> {
        self.data.get(self.at).copied()
    }

    fn take(&mut self) -> Option<u8> {
        let out = self.peek()?;
        self.at += 1;
        Some(out)
    }

    /// `parseBytes`: длина — `strconv.Atoi` цифр перед `:` (без цифр — 0).
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let start = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        let digits = &self.data[start..self.at];
        if self.take()? != b':' {
            return None;
        }
        // Цифр больше, чем влезает в int: у Go Atoi даёт MaxInt64, `p.i+n`
        // переполняется, и срез падает. Здесь это ошибка разбора.
        let n = if digits.is_empty() {
            0
        } else {
            std::str::from_utf8(digits).ok()?.parse::<usize>().ok()?
        };
        let end = self.at.checked_add(n)?;
        let out = self.data.get(self.at..end)?;
        self.at = end;
        Some(out)
    }

    /// `parseInt`: `strconv.ParseInt` до `e`; негодное число — 0, не
    /// влезающее в int64 — MaxInt64 или MinInt64, как у Go.
    fn int(&mut self) -> Option<i64> {
        if self.take()? != b'i' {
            return None;
        }
        let start = self.at;
        while self.peek()? != b'e' {
            self.at += 1;
        }
        let text = &self.data[start..self.at];
        self.at += 1;
        Some(go_parse_int(text))
    }

    /// `skip`: одно значение любой вложенности.
    fn skip(&mut self) -> Option<()> {
        // true — словарь, false — список.
        let mut open: Vec<bool> = Vec::new();
        loop {
            match self.peek()? {
                b'i' => {
                    self.int()?;
                }
                b'0'..=b'9' => {
                    self.bytes()?;
                }
                b'l' => {
                    self.at += 1;
                    open.push(false);
                }
                b'd' => {
                    self.at += 1;
                    open.push(true);
                }
                _ => return None,
            }
            loop {
                let Some(&is_dict) = open.last() else {
                    return Some(());
                };
                match self.peek() {
                    None => {
                        open.pop();
                    }
                    Some(b'e') => {
                        self.at += 1;
                        open.pop();
                    }
                    Some(_) => {
                        if is_dict {
                            self.bytes()?;
                        }
                        break;
                    }
                }
            }
        }
    }

    /// `walkDict` вместе с вложенными: сумма складывается с переполнением,
    /// поэтому порядок, в котором она набирается, не важен.
    fn walk_dict(&mut self) -> Option<i64> {
        #[derive(Clone, Copy)]
        enum Frame {
            Dict,
            Files,
        }
        if self.take()? != b'd' {
            return None;
        }
        let mut open = vec![Frame::Dict];
        let mut total = 0i64;
        while let Some(&frame) = open.last() {
            match self.peek() {
                None => {
                    open.pop();
                }
                Some(b'e') => {
                    self.at += 1;
                    open.pop();
                }
                Some(_) => match frame {
                    Frame::Dict => match self.bytes()? {
                        b"length" => total = total.wrapping_add(self.int()?),
                        b"files" => {
                            if self.take()? != b'l' {
                                return None;
                            }
                            open.push(Frame::Files);
                        }
                        _ => self.skip()?,
                    },
                    Frame::Files => {
                        if self.take()? != b'd' {
                            return None;
                        }
                        open.push(Frame::Dict);
                    }
                },
            }
        }
        Some(total)
    }
}

/// `strconv.ParseInt(s, 10, 64)` с отброшенной ошибкой: знак и цифры, иначе 0;
/// за пределами int64 — ближняя граница.
fn go_parse_int(text: &[u8]) -> i64 {
    let (negative, digits) = match text.first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return 0;
    }
    let mut value: i128 = 0;
    for &d in digits {
        value = value * 10 + i128::from(d - b'0');
        if value > i128::from(i64::MAX) + 1 {
            break;
        }
    }
    let value = if negative { -value } else { value };
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(test)]
#[path = "lostfilm_tests.rs"]
mod tests;
