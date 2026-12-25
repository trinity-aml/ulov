//! subsplease.org — публичная anime release group с JSON API, порт
//! `cron/subsplease` из jacred-go.
//!
//! `parse` обходит `/api/?f=latest`, а `parseshows` небольшими пакетами
//! проходит весь каталог шоу. Cursor и однажды найденные `sid` второго обхода
//! хранятся в `Data/temp/subsplease_shows.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use regex::Regex;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use ulov_config::TrackerSettings;
use ulov_fetch::FetchOptions;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, gostr, gourl};

use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::go_replace;
use crate::{CronError, Ctx, ParseResult, RunFlag};

pub const TRACKER: &str = "subsplease";

const PREFERRED_RES: &str = "1080";
const DEFAULT_PAGES: i64 = 2;
const MAX_PAGES: i64 = 50;
const DEFAULT_SHOW_LIMIT: i64 = 50;
const MAX_SHOW_LIMIT: i64 = 200;
const LIMIT_ERROR: &str = "subsplease: api answered limit_reached";

static SHOW_SID: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?is)<table[^>]*id=["']show-release-table["'][^>]*\bsid=["'](\d+)["']"#)
});
static SHOW_SID_LOOSE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?is)id=["']show-release-table["'][^>]*\bsid=["'](\d+)["']|\bsid=["'](\d+)["'][^>]*id=["']show-release-table["']"#,
    )
});
static SHOW_LINK: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)href=["']/shows/([^"'/]+)/?["']"#));
static MAGNET_XL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[?&]xl=(\d+)"));
static BATCH_RANGE: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+\s*~\s*\d+$"));

static RFC1123_NUMERIC: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(?i:Mon|Tue|Wed|Thu|Fri|Sat|Sun), ([0-9]{2}) ((?i:[A-Z][a-z]{2})) ([0-9]{4}) ([0-9]{1,2}):([0-9]{2}):([0-9]{2})([.,][0-9]+)? ([+-])([0-9]{2})([0-9]{2})$",
    )
});
static RFC1123_NAMED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(?i:Mon|Tue|Wed|Thu|Fri|Sat|Sun), ([0-9]{2}) ((?i:[A-Z][a-z]{2})) ([0-9]{4}) ([0-9]{1,2}):([0-9]{2}):([0-9]{2})([.,][0-9]+)? (\S+)$",
    )
});
static DATE_TIME: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^([0-9]{4})-([0-9]{2})-([0-9]{2}) ([0-9]{1,2}):([0-9]{2}):([0-9]{2})([.,][0-9]+)?$")
});
static DATE_ONLY: LazyLock<Regex> = LazyLock::new(|| re(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})$"));

#[derive(Debug, Default)]
struct Release {
    show: String,
    episode: String,
    page: String,
    release_date: String,
    downloads: Vec<Download>,
}

impl<'de> Deserialize<'de> for Release {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ReleaseVisitor;

        impl<'de> Visitor<'de> for ReleaseVisitor {
            type Value = Release;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a subsplease release object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Release, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut release = Release::default();
                while let Some(key) = map.next_key::<String>()? {
                    if gostr::equal_fold(&key, "show") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            release.show = value;
                        }
                    } else if gostr::equal_fold(&key, "episode") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            release.episode = value;
                        }
                    } else if gostr::equal_fold(&key, "page") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            release.page = value;
                        }
                    } else if gostr::equal_fold(&key, "release_date") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            release.release_date = value;
                        }
                    } else if gostr::equal_fold(&key, "time")
                        || gostr::equal_fold(&key, "image_url")
                        || gostr::equal_fold(&key, "xdcc")
                    {
                        // These fields are not stored, but encoding/json still
                        // validates their declared string type. A bad one makes
                        // Go skip the whole release.
                        map.next_value::<Option<String>>()?;
                    } else if gostr::equal_fold(&key, "downloads") {
                        release.downloads = map
                            .next_value::<Option<Vec<Option<Download>>>>()?
                            .unwrap_or_default()
                            .into_iter()
                            .flatten()
                            .collect();
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(release)
            }
        }

        deserializer.deserialize_map(ReleaseVisitor)
    }
}

#[derive(Debug, Default)]
struct Download {
    res: String,
    magnet: String,
}

impl<'de> Deserialize<'de> for Download {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DownloadVisitor;

        impl<'de> Visitor<'de> for DownloadVisitor {
            type Value = Download;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a subsplease download object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Download, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut download = Download::default();
                while let Some(key) = map.next_key::<String>()? {
                    if gostr::equal_fold(&key, "res") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            download.res = value;
                        }
                    } else if gostr::equal_fold(&key, "magnet") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            download.magnet = value;
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(download)
            }
        }

        deserializer.deserialize_map(DownloadVisitor)
    }
}

#[derive(Debug)]
struct SubError {
    message: String,
    rate_limited: bool,
}

impl SubError {
    fn new(message: impl Into<String>) -> SubError {
        SubError {
            message: message.into(),
            rate_limited: false,
        }
    }

    fn limit() -> SubError {
        SubError {
            message: LIMIT_ERROR.into(),
            rate_limited: true,
        }
    }

    fn context(self, context: &str) -> SubError {
        SubError {
            message: format!("{context}: {}", self.message),
            rate_limited: self.rate_limited,
        }
    }

    fn status(&self) -> &'static str {
        if self.rate_limited {
            "rate_limited"
        } else {
            "error"
        }
    }

    fn cron(self) -> CronError {
        CronError::new(self.message)
    }
}

pub struct Parser {
    ctx: Arc<Ctx>,
    working: AtomicBool,
    shows_working: AtomicBool,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser {
            ctx,
            working: AtomicBool::new(false),
            shows_working: AtomicBool::new(false),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.subs_please.clone()
    }

    fn host(&self) -> String {
        self.settings().host.trim_end_matches('/').to_string()
    }

    async fn delay(&self) {
        self.ctx.delay(self.settings().parse_delay).await;
    }

    async fn fetch_with_accept(&self, url: &str, accept: &str) -> Result<String, SubError> {
        let settings = self.settings();
        let options = FetchOptions {
            extra_headers: vec![("Accept".into(), accept.into())],
            ..FetchOptions::default()
        };
        let response = self
            .ctx
            .fetcher
            .request(url, &settings, options)
            .await
            .map_err(|e| SubError::new(e.to_string()))?;
        if response.status >= 400 {
            return Err(SubError::new(format!("http {}", response.status)));
        }
        Ok(response.text())
    }

    async fn fetch_json(&self, url: &str) -> Result<String, SubError> {
        let body = self.fetch_with_accept(url, "application/json").await?;
        if is_limit_reached(&body) {
            return Err(SubError::limit());
        }
        Ok(body)
    }

    async fn fetch_text(&self, url: &str) -> Result<String, SubError> {
        self.fetch_with_accept(url, "text/html,application/xhtml+xml,*/*;q=0.8")
            .await
    }

    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        let cfg = self.ctx.config();
        let db = self.ctx.db.clone();
        let plog = crate::ParserLog::new(
            TRACKER,
            &db.data_dir().join("log"),
            cfg.log_parsers && self.settings().log,
        );
        let attempt = cfg.tracks_attempt;
        tokio::task::spawn_blocking(move || {
            crate::save::save_torrents_at_record_time(&db, TRACKER, torrents, attempt, &plog)
        })
        .await
        .map_err(|error| CronError::new(error.to_string()))?
        .map_err(CronError::new)
    }

    /// `/cron/subsplease/parse`: newest releases, page zero first.
    pub async fn parse(&self, pages: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_working) = RunFlag::try_take(&self.working) else {
            return Ok(ParseResult::with_status("work"));
        };
        let host = self.host();
        if host.is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }

        let page_cap = normalized_pages(pages);
        let mut result = ParseResult::with_status("ok");
        let local_zone = self.ctx.local_zone();

        for page in 0..page_cap {
            if page > 0 {
                self.delay().await;
            }
            let mut url = format!("{host}/api/?f=latest&tz=UTC");
            if page > 0 {
                url.push_str(&format!("&p={page}"));
            }
            let body = match self.fetch_json(&url).await {
                Ok(body) => body,
                Err(error) if page == 0 => {
                    result.status = error.status().into();
                    return Err((result, error.context("subsplease: latest page 0").cron()));
                }
                Err(error) => {
                    tracing::warn!(page, error = %error.message, "subsplease latest page failed");
                    result.failed += 1;
                    break;
                }
            };
            let items = match parse_latest_json(&body, &host, &local_zone) {
                Ok(items) => items,
                Err(error) if page == 0 => {
                    return Err((result, error.context("subsplease: latest page 0").cron()));
                }
                Err(error) => {
                    tracing::warn!(page, error = %error.message, "subsplease latest page is unparseable");
                    result.failed += 1;
                    break;
                }
            };
            if items.is_empty() {
                break;
            }
            result.fetched += items.len();
            let saved = match self.save(items).await {
                Ok(saved) => saved,
                Err(error) => return Err((result, error)),
            };
            result.add(saved);
        }
        Ok(result)
    }

    /// `/cron/subsplease/parseshows`: a persisted batch of the full catalogue.
    pub async fn parse_shows(
        &self,
        limit: i64,
        reset: bool,
    ) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_working) = RunFlag::try_take(&self.shows_working) else {
            return Ok(ParseResult::with_status("work"));
        };
        let host = self.host();
        if host.is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }
        let take = normalized_show_limit(limit);
        let mut state = self.load_checkpoint(reset);
        let mut result = ParseResult::with_status("ok");
        let local_zone = self.ctx.local_zone();

        let schedule = match self
            .fetch_json(&format!("{host}/api/?f=schedule&tz=UTC"))
            .await
        {
            Ok(body) => parse_schedule_page_slugs(&body),
            Err(error) => {
                tracing::warn!(error = %error.message, "subsplease schedule unavailable");
                Vec::new()
            }
        };
        state.schedule_priority = schedule.clone();
        self.delay().await;

        let index = match self.fetch_text(&format!("{host}/shows/")).await {
            Ok(body) => body,
            Err(error) => {
                result.status = error.status().into();
                return Err((result, error.context("subsplease: show index").cron()));
            }
        };
        let catalog = parse_show_slugs_from_index_html(&index);
        let work_order = merge_unique(&schedule, &catalog);
        if work_order.is_empty() {
            return Err((
                result,
                CronError::new("subsplease: neither the schedule nor the catalogue yielded a show"),
            ));
        }
        for slug in &work_order {
            state.ensure(slug);
        }

        let start = if state.cursor < 0 || state.cursor > work_order.len() as i64 {
            0
        } else {
            state.cursor as usize
        };
        let mut processed = 0i64;

        for offset in 0..take {
            let Some(slug) = work_order.get(start + offset) else {
                break;
            };
            if processed > 0 {
                self.delay().await;
            }

            let mut sid = state.ensure(slug).sid.clone();
            if sid.trim().is_empty() {
                let show_page = match self.fetch_text(&format!("{host}/shows/{slug}/")).await {
                    Ok(body) => body,
                    Err(error) => {
                        tracing::warn!(slug, error = %error.message, "subsplease show page failed");
                        result.failed += 1;
                        processed += 1;
                        continue;
                    }
                };
                sid = extract_show_sid(&show_page);
                if sid.is_empty() {
                    tracing::warn!(slug, "subsplease show page has no sid");
                    result.failed += 1;
                    processed += 1;
                    continue;
                }
                state.ensure(slug).sid.clone_from(&sid);
                self.persist_checkpoint(&state);
                self.delay().await;
            }

            let show_url = format!(
                "{host}/api/?f=show&tz=UTC&sid={}",
                gourl::query_escape(sid.as_bytes())
            );
            let body = match self.fetch_json(&show_url).await {
                Ok(body) => body,
                Err(error) => {
                    tracing::warn!(slug, sid, error = %error.message, "subsplease show API failed");
                    result.failed += 1;
                    processed += 1;
                    if error.rate_limited {
                        result.status = "rate_limited".into();
                        break;
                    }
                    continue;
                }
            };
            let items = match parse_show_json(&body, &host, slug, &local_zone) {
                Ok(items) => items,
                Err(error) => {
                    tracing::warn!(slug, sid, error = %error.message, "subsplease show API is unparseable");
                    result.failed += 1;
                    processed += 1;
                    continue;
                }
            };
            result.fetched += items.len();
            let title = first_name(&items, &state.ensure(slug).title);
            let (batch_count, episode_count) = count_sections(&items);
            let saved = match self.save(items).await {
                Ok(saved) => saved,
                Err(error) => {
                    self.persist_checkpoint(&state);
                    return Err((result, error));
                }
            };
            result.add(saved);

            let now = gotime::format_rfc3339_utc(GoTime::now());
            let entry = state.ensure(slug);
            entry.title = title;
            entry.last_fetched.clone_from(&now);
            entry.batch_count = batch_count;
            entry.episode_count = episode_count;
            processed += 1;
            state.cursor = start as i64 + processed;
            state.updated_at = now;
            self.persist_checkpoint(&state);
        }

        if state.cursor >= work_order.len() as i64 {
            state.cursor = 0;
        }
        state.updated_at = gotime::format_rfc3339_utc(GoTime::now());
        self.persist_checkpoint(&state);
        Ok(result)
    }

    fn checkpoint_path(&self) -> PathBuf {
        self.ctx.temp_dir().join("subsplease_shows.json")
    }

    fn load_checkpoint(&self, reset: bool) -> Checkpoint {
        if reset {
            return Checkpoint::default();
        }
        let Ok(data) = std::fs::read(self.checkpoint_path()) else {
            return Checkpoint::default();
        };
        match serde_json::from_slice(&data) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, "subsplease checkpoint unreadable, starting from the top");
                Checkpoint::default()
            }
        }
    }

    fn persist_checkpoint(&self, state: &Checkpoint) {
        let path = self.checkpoint_path();
        let Some(dir) = path.parent() else { return };
        if let Err(error) = std::fs::create_dir_all(dir) {
            tracing::warn!(path = %dir.display(), %error, "cannot create subsplease checkpoint directory");
            return;
        }
        let Some(json) = encode_checkpoint(state) else {
            return;
        };
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        if let Err(error) = std::fs::write(&tmp, json.as_bytes()) {
            tracing::warn!(%error, "cannot write subsplease checkpoint");
            return;
        }
        if let Err(error) = std::fs::rename(&tmp, &path) {
            tracing::warn!(%error, "cannot replace subsplease checkpoint");
        }
    }
}

/// `json.MarshalIndent(state, "", "  ")`: отступ в два пробела, без перевода
/// строки в конце, HTML-значимые символы экранированы.
fn encode_checkpoint(state: &Checkpoint) -> Option<String> {
    let json = serde_json::to_string_pretty(state).ok()?;
    Some(go_replace(
        &json,
        &[
            ("<", "\\u003c"),
            (">", "\\u003e"),
            ("&", "\\u0026"),
            ("\u{2028}", "\\u2028"),
            ("\u{2029}", "\\u2029"),
        ],
    ))
}

fn normalized_pages(pages: i64) -> i64 {
    if pages <= 0 {
        DEFAULT_PAGES
    } else {
        pages.clamp(1, MAX_PAGES)
    }
}

fn normalized_show_limit(limit: i64) -> usize {
    (if limit <= 0 {
        DEFAULT_SHOW_LIMIT
    } else {
        limit.clamp(1, MAX_SHOW_LIMIT)
    }) as usize
}

fn parse_latest_json(
    body: &str,
    host: &str,
    local_zone: &TimeZone,
) -> Result<Vec<Torrent>, SubError> {
    if is_limit_reached(body) {
        return Err(SubError::limit());
    }
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed == "[]" || trimmed == "null" {
        return Ok(Vec::new());
    }
    let root: BTreeMap<String, Box<RawValue>> = serde_json::from_str(body)
        .map_err(|error| SubError::new(format!("decode latest: {error}")))?;
    let mut out = Vec::with_capacity(root.len());
    for raw in root.into_values() {
        let Ok(release) = serde_json::from_str::<Release>(raw.get()) else {
            continue;
        };
        if let Some(torrent) = build_torrent(release, host, "", local_zone) {
            out.push(torrent);
        }
    }
    Ok(out)
}

fn parse_show_json(
    body: &str,
    host: &str,
    page_slug: &str,
    local_zone: &TimeZone,
) -> Result<Vec<Torrent>, SubError> {
    if is_limit_reached(body) {
        return Err(SubError::limit());
    }
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed == "[]" || trimmed == "null" {
        return Ok(Vec::new());
    }
    let root: BTreeMap<String, Box<RawValue>> = serde_json::from_str(body)
        .map_err(|error| SubError::new(format!("decode show: {error}")))?;
    let mut out = Vec::new();
    for section in ["batch", "episode"] {
        let Some(raw_bag) = root.get(section) else {
            continue;
        };
        let Ok(bag) = serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(raw_bag.get()) else {
            continue;
        };
        for raw in bag.into_values() {
            let Ok(mut release) = serde_json::from_str::<Release>(raw.get()) else {
                continue;
            };
            if release.page.trim().is_empty() {
                release.page = page_slug.to_string();
            }
            if let Some(torrent) = build_torrent(release, host, section, local_zone) {
                out.push(torrent);
            }
        }
    }
    Ok(out)
}

fn build_torrent(
    release: Release,
    host: &str,
    section: &str,
    local_zone: &TimeZone,
) -> Option<Torrent> {
    let show = release.show.trim();
    let episode = release.episode.trim();
    let page = release.page.trim();
    if show.is_empty() || episode.is_empty() || page.is_empty() {
        return None;
    }
    let magnet = release
        .downloads
        .iter()
        .find(|download| gostr::equal_fold(download.res.trim(), PREFERRED_RES))?
        .magnet
        .trim();
    if magnet.is_empty() {
        return None;
    }

    let batch = gostr::equal_fold(section, "batch") || is_batch_episode(episode);
    let created = parse_release_date(&release.release_date, local_zone).unwrap_or_else(GoTime::now);
    Some(
        TorrentRecord {
            tracker_name: TRACKER.into(),
            types: vec!["anime".into()],
            url: build_url(host, page, episode),
            title: build_title(show, episode, batch),
            name: show.into(),
            original_name: show.into(),
            sid: 1,
            size_name: format_size(magnet_size_bytes(magnet)),
            magnet: magnet.into(),
            create_time: gotime::format_rfc3339_utc(created),
            update_time: gotime::format_rfc3339_utc(GoTime::now()),
            ..TorrentRecord::default()
        }
        .to_map(),
    )
}

fn build_url(host: &str, page: &str, episode: &str) -> String {
    format!(
        "{}/shows/{}/?ep={}&res={PREFERRED_RES}",
        host.trim_end_matches('/'),
        page.trim_matches('/'),
        gourl::query_escape(episode.as_bytes())
    )
}

fn build_title(show: &str, episode: &str, batch: bool) -> String {
    let episode = if episode.trim().is_empty() {
        "?"
    } else {
        episode.trim()
    };
    let mut title = format!(
        "[SubsPlease] {} - {episode} ({PREFERRED_RES}p)",
        show.trim()
    );
    if batch {
        title.push_str(" [Batch]");
    }
    title
}

fn is_batch_episode(episode: &str) -> bool {
    let episode = episode.trim();
    !episode.is_empty() && (episode.contains('-') || BATCH_RANGE.is_match(episode))
}

fn is_limit_reached(body: &str) -> bool {
    gostr::to_lower(body).contains("limit_reached")
}

#[derive(Default)]
struct ScheduleRoot {
    schedule: BTreeMap<String, Option<Vec<Option<ScheduleItem>>>>,
}

impl<'de> Deserialize<'de> for ScheduleRoot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ScheduleRootVisitor;

        impl<'de> Visitor<'de> for ScheduleRootVisitor {
            type Value = ScheduleRoot;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a subsplease schedule object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<ScheduleRoot, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut root = ScheduleRoot::default();
                while let Some(key) = map.next_key::<String>()? {
                    if gostr::equal_fold(&key, "schedule") {
                        root.schedule = map
                            .next_value::<Option<
                                BTreeMap<String, Option<Vec<Option<ScheduleItem>>>>,
                            >>()?
                            .unwrap_or_default();
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(root)
            }
        }

        deserializer.deserialize_map(ScheduleRootVisitor)
    }
}

#[derive(Default)]
struct ScheduleItem {
    page: String,
}

impl<'de> Deserialize<'de> for ScheduleItem {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ScheduleItemVisitor;

        impl<'de> Visitor<'de> for ScheduleItemVisitor {
            type Value = ScheduleItem;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a subsplease schedule item")
            }

            fn visit_map<A>(self, mut map: A) -> Result<ScheduleItem, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut item = ScheduleItem::default();
                while let Some(key) = map.next_key::<String>()? {
                    if gostr::equal_fold(&key, "page") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            item.page = value;
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(item)
            }
        }

        deserializer.deserialize_map(ScheduleItemVisitor)
    }
}

fn parse_schedule_page_slugs(body: &str) -> Vec<String> {
    let Ok(root) = serde_json::from_str::<ScheduleRoot>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for items in root.schedule.into_values().flatten() {
        for item in items.into_iter().flatten() {
            let slug = item.page.trim();
            if slug.is_empty() || !seen.insert(gostr::to_lower(slug)) {
                continue;
            }
            out.push(slug.to_string());
        }
    }
    out
}

fn parse_show_slugs_from_index_html(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for captures in SHOW_LINK.captures_iter(html) {
        let slug = captures.get(1).map_or("", |m| m.as_str()).trim();
        if slug.is_empty()
            || gostr::equal_fold(slug, "shows")
            || !seen.insert(gostr::to_lower(slug))
        {
            continue;
        }
        out.push(slug.to_string());
    }
    out
}

fn extract_show_sid(html: &str) -> String {
    if let Some(captures) = SHOW_SID.captures(html) {
        return captures.get(1).map_or("", |m| m.as_str()).to_string();
    }
    if let Some(captures) = SHOW_SID_LOOSE.captures(html) {
        return captures
            .get(1)
            .or_else(|| captures.get(2))
            .map_or("", |m| m.as_str())
            .to_string();
    }
    String::new()
}

fn magnet_size_bytes(magnet: &str) -> i64 {
    MAGNET_XL
        .captures(magnet)
        .and_then(|captures| captures.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .filter(|&size| size > 0)
        .unwrap_or(0)
}

fn format_size(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    const GB: i64 = 1 << 30;
    const TB: i64 = 1 << 40;
    if bytes >= TB {
        format!("{:.2} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else {
        format!("{:.2} Mb", bytes as f64 / (1_i64 << 20) as f64)
    }
}

fn parse_release_date(value: &str, local_zone: &TimeZone) -> Option<GoTime> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(c) = RFC1123_NUMERIC.captures(value) {
        let offset_hour = capture_i32(&c, 9)?;
        let offset_minute = capture_i32(&c, 10)?;
        // time.Parse checks the two components before combining them. Its
        // range is deliberately inclusive: offsets such as +24:60 occur in
        // the wild and Go accepts them.
        if offset_hour > 24 || offset_minute > 60 {
            return None;
        }
        let sign = if c.get(8)?.as_str() == "-" { -1 } else { 1 };
        let offset = sign * (offset_hour * 3600 + offset_minute * 60);
        return strict_time(
            capture_i16(&c, 3)?,
            month(c.get(2)?.as_str())?,
            capture_i8(&c, 1)?,
            capture_i8(&c, 4)?,
            capture_i8(&c, 5)?,
            capture_i8(&c, 6)?,
            fraction_nanos(c.get(7).map(|m| m.as_str()))?,
            offset,
        );
    }
    if let Some(c) = RFC1123_NAMED.captures(value) {
        let zone_name = c.get(8)?.as_str();
        if !valid_go_zone_name(zone_name) {
            return None;
        }
        return strict_named_time(
            capture_i16(&c, 3)?,
            month(c.get(2)?.as_str())?,
            capture_i8(&c, 1)?,
            capture_i8(&c, 4)?,
            capture_i8(&c, 5)?,
            capture_i8(&c, 6)?,
            fraction_nanos(c.get(7).map(|m| m.as_str()))?,
            zone_name,
            local_zone,
        );
    }
    if let Some(time) = gotime::parse_rfc3339_strict(value) {
        return Some(time);
    }
    if let Some(c) = DATE_TIME.captures(value) {
        return strict_time(
            capture_i16(&c, 1)?,
            capture_i8(&c, 2)?,
            capture_i8(&c, 3)?,
            capture_i8(&c, 4)?,
            capture_i8(&c, 5)?,
            capture_i8(&c, 6)?,
            fraction_nanos(c.get(7).map(|m| m.as_str()))?,
            0,
        );
    }
    if let Some(c) = DATE_ONLY.captures(value) {
        return strict_time(
            capture_i16(&c, 1)?,
            capture_i8(&c, 2)?,
            capture_i8(&c, 3)?,
            0,
            0,
            0,
            0,
            0,
        );
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn strict_time(
    year: i16,
    month: i8,
    day: i8,
    hour: i8,
    minute: i8,
    second: i8,
    nanos: i32,
    offset: i32,
) -> Option<GoTime> {
    let civil = DateTime::new(year, month, day, hour, minute, second, nanos).ok()?;
    let timestamp = civil.to_zoned_datetime(TimeZone::UTC).ok()?.timestamp();
    Some(GoTime::from_unix(
        timestamp.as_second() - i64::from(offset),
        i64::from(timestamp.subsec_nanosecond()),
    ))
}

#[allow(clippy::too_many_arguments)]
fn strict_named_time(
    year: i16,
    month: i8,
    day: i8,
    hour: i8,
    minute: i8,
    second: i8,
    nanos: i32,
    zone_name: &str,
    local_zone: &TimeZone,
) -> Option<GoTime> {
    if zone_name == "UTC" {
        return strict_time(year, month, day, hour, minute, second, nanos, 0);
    }
    if gmt_offset(zone_name).is_some() || signed_zone_hour(zone_name).is_some() {
        // time.Parse's special GMT+N adjustment and fabricated numeric-name
        // zones both disappear after the Go parser calls UTC(): the numeric
        // wall clock in the input is the resulting UTC wall clock.
        return strict_time(year, month, day, hour, minute, second, nanos, 0);
    }

    let civil = DateTime::new(year, month, day, hour, minute, second, nanos).ok()?;
    let pseudo = civil.to_zoned_datetime(TimeZone::UTC).ok()?.timestamp();

    // Go scans every zone type from Local, including historical ones, first
    // looking for an offset whose abbreviation is in effect for this wall
    // clock and then falling back to the first plain name match. Reconstruct
    // that set from Jiff's transition table so names such as Jerusalem's JMT
    // work even though they disappeared a century ago.
    let mut transitions = local_zone
        .preceding(pseudo)
        .map(|transition| {
            (
                transition.abbreviation().to_string(),
                transition.offset().seconds(),
            )
        })
        .collect::<Vec<_>>();
    transitions.reverse();

    let first = local_zone.to_offset_info(Timestamp::MIN);
    let current = local_zone.to_offset_info(pseudo);
    let mut zone_types = vec![(first.abbreviation().to_string(), first.offset().seconds())];
    zone_types.extend(transitions);
    zone_types.push((
        current.abbreviation().to_string(),
        current.offset().seconds(),
    ));
    zone_types.extend(local_zone.following(pseudo).take(32).map(|transition| {
        (
            transition.abbreviation().to_string(),
            transition.offset().seconds(),
        )
    }));

    let mut seen = BTreeSet::new();
    zone_types.retain(|entry| seen.insert(entry.clone()));
    for (name, candidate_offset) in &zone_types {
        if name != zone_name {
            continue;
        }
        let actual = Timestamp::new(
            pseudo.as_second() - i64::from(*candidate_offset),
            pseudo.subsec_nanosecond(),
        )
        .ok()?;
        let info = local_zone.to_offset_info(actual);
        if info.abbreviation() == zone_name {
            return strict_time(
                year,
                month,
                day,
                hour,
                minute,
                second,
                nanos,
                info.offset().seconds(),
            );
        }
    }
    if let Some((_, offset)) = zone_types.iter().find(|(name, _)| name == zone_name) {
        return strict_time(year, month, day, hour, minute, second, nanos, *offset);
    }

    // Unknown syntactically valid abbreviations become fabricated zero-offset
    // locations in time.Parse.
    strict_time(year, month, day, hour, minute, second, nanos, 0)
}

fn fraction_nanos(value: Option<&str>) -> Option<i32> {
    let Some(value) = value else { return Some(0) };
    let digits = value.as_bytes().get(1..)?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut nanos = 0i32;
    let mut scale = 100_000_000;
    for digit in digits.iter().take(9) {
        nanos += i32::from(*digit - b'0') * scale;
        scale /= 10;
    }
    Some(nanos)
}

fn valid_go_zone_name(value: &str) -> bool {
    if value == "UTC" || matches!(value, "ChST" | "MeST") {
        return true;
    }
    if value == "GMT" || gmt_offset(value).is_some() {
        return true;
    }
    if signed_zone_hour(value).is_some() {
        return true;
    }
    let bytes = value.as_bytes();
    if !bytes.iter().all(u8::is_ascii_uppercase) {
        return false;
    }
    match bytes.len() {
        3 => true,
        4 => bytes[3] == b'T' || value == "WITA",
        5 => bytes[4] == b'T',
        _ => false,
    }
}

fn gmt_offset(value: &str) -> Option<i32> {
    let rest = value.strip_prefix("GMT")?;
    if rest.is_empty() {
        return Some(0);
    }
    let (sign, hours) = signed_zone_hour(rest)?;
    Some(sign * hours * 3600)
}

fn signed_zone_hour(value: &str) -> Option<(i32, i32)> {
    let (sign, digits) = match value.as_bytes().first()? {
        b'+' => (1, &value[1..]),
        b'-' => (-1, &value[1..]),
        _ => return None,
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours = digits.parse::<i32>().ok()?;
    (hours <= 23).then_some((sign, hours))
}

fn capture_i8(c: &regex::Captures<'_>, index: usize) -> Option<i8> {
    c.get(index)?.as_str().parse().ok()
}

fn capture_i16(c: &regex::Captures<'_>, index: usize) -> Option<i16> {
    c.get(index)?.as_str().parse().ok()
}

fn capture_i32(c: &regex::Captures<'_>, index: usize) -> Option<i32> {
    c.get(index)?.as_str().parse().ok()
}

fn month(value: &str) -> Option<i8> {
    [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|month| gostr::equal_fold(month, value))
    .map(|index| index as i8 + 1)
}

#[derive(Debug, Default, Serialize)]
struct ShowEntry {
    #[serde(skip_serializing_if = "String::is_empty")]
    sid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    title: String,
    #[serde(rename = "lastFetched", skip_serializing_if = "String::is_empty")]
    last_fetched: String,
    #[serde(rename = "batchCount", skip_serializing_if = "is_zero")]
    batch_count: i64,
    #[serde(rename = "episodeCount", skip_serializing_if = "is_zero")]
    episode_count: i64,
}

impl<'de> Deserialize<'de> for ShowEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ShowEntryVisitor;

        impl<'de> Visitor<'de> for ShowEntryVisitor {
            type Value = ShowEntry;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a subsplease show entry")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entry = ShowEntry::default();
                while let Some(key) = map.next_key::<String>()? {
                    if gostr::equal_fold(&key, "sid") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            entry.sid = value;
                        }
                    } else if gostr::equal_fold(&key, "title") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            entry.title = value;
                        }
                    } else if gostr::equal_fold(&key, "lastFetched") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            entry.last_fetched = value;
                        }
                    } else if gostr::equal_fold(&key, "batchCount") {
                        if let Some(value) = map.next_value::<Option<i64>>()? {
                            entry.batch_count = value;
                        }
                    } else if gostr::equal_fold(&key, "episodeCount") {
                        if let Some(value) = map.next_value::<Option<i64>>()? {
                            entry.episode_count = value;
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(entry)
            }
        }

        deserializer.deserialize_map(ShowEntryVisitor)
    }
}

#[derive(Debug, Default, Serialize)]
struct Checkpoint {
    cursor: i64,
    #[serde(rename = "updatedAt", skip_serializing_if = "String::is_empty")]
    updated_at: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    shows: BTreeMap<String, ShowEntry>,
    #[serde(
        rename = "schedulePrioritySlugs",
        skip_serializing_if = "Vec::is_empty"
    )]
    schedule_priority: Vec<String>,
}

impl<'de> Deserialize<'de> for Checkpoint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct CheckpointVisitor;

        impl<'de> Visitor<'de> for CheckpointVisitor {
            type Value = Checkpoint;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a subsplease checkpoint or null")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(Checkpoint::default())
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(Checkpoint::default())
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut state = Checkpoint::default();
                while let Some(key) = map.next_key::<String>()? {
                    if gostr::equal_fold(&key, "cursor") {
                        if let Some(value) = map.next_value::<Option<i64>>()? {
                            state.cursor = value;
                        }
                    } else if gostr::equal_fold(&key, "updatedAt") {
                        if let Some(value) = map.next_value::<Option<String>>()? {
                            state.updated_at = value;
                        }
                    } else if gostr::equal_fold(&key, "shows") {
                        match map.next_value::<Option<BTreeMap<String, Option<ShowEntry>>>>()? {
                            None => state.shows.clear(),
                            Some(rows) => {
                                for (slug, entry) in rows {
                                    // Go keeps a nil *showEntry here and later panics when the
                                    // slug is visited. Keep the key but normalize it to an empty
                                    // entry so a damaged checkpoint remains recoverable.
                                    state.shows.insert(slug, entry.unwrap_or_default());
                                }
                            }
                        }
                    } else if gostr::equal_fold(&key, "schedulePrioritySlugs") {
                        match map.next_value::<Option<Vec<Option<String>>>>()? {
                            None => state.schedule_priority.clear(),
                            Some(rows) => {
                                let old = std::mem::take(&mut state.schedule_priority);
                                state.schedule_priority = rows
                                    .into_iter()
                                    .enumerate()
                                    .map(|(index, value)| {
                                        value.unwrap_or_else(|| {
                                            old.get(index).cloned().unwrap_or_default()
                                        })
                                    })
                                    .collect();
                            }
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(state)
            }
        }

        deserializer.deserialize_any(CheckpointVisitor)
    }
}

impl Checkpoint {
    fn ensure(&mut self, slug: &str) -> &mut ShowEntry {
        self.shows.entry(slug.to_string()).or_default()
    }
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

fn merge_unique(first: &[String], second: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for value in first.iter().chain(second) {
        let value = value.trim();
        if value.is_empty() || !seen.insert(gostr::to_lower(value)) {
            continue;
        }
        out.push(value.to_string());
    }
    out
}

fn count_sections(items: &[Torrent]) -> (i64, i64) {
    let batches = items
        .iter()
        .filter(|item| {
            item.get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| title.contains("[Batch]"))
        })
        .count() as i64;
    (batches, items.len() as i64 - batches)
}

fn first_name(items: &[Torrent], fallback: &str) -> String {
    items
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .find(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

#[cfg(test)]
#[path = "subsplease_tests.rs"]
mod tests;
