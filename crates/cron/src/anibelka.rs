//! anibelka.com — аниме-трекер на phpBB, порт `cron/anibelka` из jacred-go.
//!
//! - Списки — `viewforum.php?f=<id>&start=<n>`, по 15 тем на странице.
//! - В каждой теме один `.torrent` и постер; торрент — ссылка с
//!   `tooltip="Скачать торрент"`.
//! - Magnet в разметке нет: он считается из скачанного `.torrent`.
//! - Парсер намеренно без входа. Файл, скачанный под учётной записью, несёт
//!   личный passkey в адресе трекера, и тот попал бы в каждый magnet, который
//!   база раздаёт через поиск и `/sync`. Infohash у гостя тот же.
//!
//! Отличия от Go:
//! - `parsealltask` обходит разделы по номеру; в Go это обход карты.
//! - `updatetasksparse` не держит замок задач, пока качает страницы. В Go
//!   держит, и `parse`, вызванный в это время, ждёт, пока он кончится.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::{Value, json};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, search_name};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::text::{first_non_empty, html_unescape, strip_tags_and_collapse_spaces};
use crate::torrent::torrent_to_magnet;
use crate::{CronError, Ctx, ParseResult, RunFlag};

pub const TRACKER: &str = "anibelka";

/// Тем на странице списка; страницы — `?start=N`.
const TOPICS_PER_PAGE: i64 = 15;

/// Раздел меню «Скачать аниме». Всё на сайте — аниме, тип записи один.
#[derive(Debug, Clone, Copy)]
pub struct Section {
    pub id: &'static str,
    pub name: &'static str,
}

pub const SECTIONS: [Section; 5] = [
    Section {
        id: "32",
        name: "Универсальные",
    },
    Section {
        id: "33",
        name: "С озвучкой",
    },
    Section {
        id: "34",
        name: "С субтитрами",
    },
    Section {
        id: "36",
        name: "Полнометражки",
    },
    Section {
        id: "37",
        name: "PSP",
    },
];

fn section_by_id(id: &str) -> Option<Section> {
    SECTIONS.iter().copied().find(|s| s.id == id)
}

static ROW_TOPIC: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?is)href="\./viewtopic\.php\?t=(\d+)[^"]*"\s+class="topictitle">(.*?)</a>"#)
});
static PAGE_START: LazyLock<Regex> = LazyLock::new(|| re(r"start=(\d+)"));
static TORRENT_LINK: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?is)href="\./download/file\.php\?id=(\d+)[^"]*"[^>]*tooltip="Скачать торрент""#)
});
static SIZE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?is)Размер:\s*<b>([0-9.,]+)&nbsp;(КБ|МБ|ГБ|ТБ)</b>"));
static ADDED: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?is)Добавлен:\s*<b>\s*<span[^>]*>([^<]+)</span>"));
static SEED: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)Сидеров:\s*<span class="seed">\s*<b>(\d+)</b>"#));
static LEECH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)Личеров:\s*<span class="leech">\s*<b>(\d+)</b>"#));
static TAG: LazyLock<Regex> = LazyLock::new(|| re(r"^\[(\w+)\]\s*"));
static YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"\[(\d{4})"));
static LATIN: LazyLock<Regex> = LazyLock::new(|| re("[A-Za-z]"));
static CYRILLIC: LazyLock<Regex> = LazyLock::new(|| re("[А-Яа-яЁё]"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));
static RU_DATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(\d{1,2})\s+([А-Яа-яЁё]+)\s+(\d{4})(?:,\s*(\d{2}):(\d{2}))?"));

/// Сокращённые названия месяцев на сайте.
const RU_MONTHS: [&str; 12] = [
    "янв", "фев", "мар", "апр", "май", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
];

/// Строка списка.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingItem {
    pub topic_id: String,
    pub title: String,
}

/// То, что тема добавляет к строке списка.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicInfo {
    pub torrent_id: String,
    pub size_name: String,
    pub sid: i64,
    pub pir: i64,
    pub create_time: GoTime,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    loc: TimeZone,
    /// Один флаг на `parse` и `parsealltask`, а не по флагу на каждый: иначе
    /// два обхода идут одновременно по одному трекеру.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    update_lock: tokio::sync::Mutex<()>,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let loc = TimeZone::get("Europe/Moscow").unwrap_or_else(|_| TimeZone::system());
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        Parser {
            ctx,
            loc,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            update_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn host(&self) -> String {
        self.ctx
            .config()
            .trackers
            .anibelka
            .host
            .trim()
            .trim_end_matches('/')
            .to_string()
    }

    async fn delay(&self) {
        let ms = self.ctx.config().trackers.anibelka.parse_delay;
        self.ctx.delay(ms).await;
    }

    async fn fetch(&self, url: &str) -> Result<ulov_fetch::FetchResult, CronError> {
        let cfg = self.ctx.config();
        self.ctx
            .fetcher
            .get(url, &cfg.trackers.anibelka)
            .await
            .map_err(|e| CronError::new(e.to_string()))
    }

    async fn fetch_page(&self, url: &str) -> Result<String, CronError> {
        let res = self.fetch(url).await?;
        if res.status >= 400 {
            return Err(CronError::new(format!("http {}", res.status)));
        }
        Ok(res.text())
    }

    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        let log = self.ctx.config().trackers.anibelka.log;
        self.ctx.save(TRACKER, log, torrents).await
    }

    fn forum_url(&self, sec: Section, page: i64) -> String {
        forum_url(&self.host(), sec, page)
    }

    /// `Parse`: одна страница каждого раздела, `page` с нуля.
    pub async fn parse(&self, page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.host().is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        let mut res = ParseResult::with_status("ok");
        for (idx, sec) in SECTIONS.iter().enumerate() {
            if idx > 0 {
                self.delay().await;
            }
            let (torrents, items) = match self.parse_section_page(*sec, page).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::info!(
                        "anibelka: section {} page {page} error: {e} (continuing)",
                        sec.id
                    );
                    continue;
                }
            };
            res.fetched += torrents.len();
            if torrents.is_empty() {
                continue;
            }
            let n = torrents.len();
            let saved = match self.save(torrents).await {
                Ok(s) => s,
                Err(e) => return Err((res, e)),
            };
            res.add(saved);
            tracing::info!(
                "anibelka: f={} page={page} topics={} torrents={n} added={} skipped={} failed={}",
                sec.id,
                items.len(),
                saved.added,
                saved.skipped,
                saved.failed
            );
        }
        tracing::info!(
            "anibelka: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `parseSectionPage`: страница списка и все её темы.
    async fn parse_section_page(
        &self,
        sec: Section,
        page: i64,
    ) -> Result<(Vec<Torrent>, Vec<ListingItem>), CronError> {
        let body = self.fetch_page(&self.forum_url(sec, page)).await?;
        let items = parse_listing_html(&body);
        let mut out = Vec::with_capacity(items.len());
        let now = gotime::format_rfc3339_nano(GoTime::now());
        for it in &items {
            self.delay().await;
            match self.build_from_topic(it, &now).await {
                Ok(Some(rec)) => out.push(rec),
                Ok(None) => {}
                Err(e) => {
                    tracing::info!("anibelka: topic t={} error: {e} (skipping)", it.topic_id);
                }
            }
        }
        Ok((out, items))
    }

    /// `buildFromTopic`: тема, её `.torrent` и запись. `None` — в теме нет торрента.
    async fn build_from_topic(
        &self,
        it: &ListingItem,
        now: &str,
    ) -> Result<Option<Torrent>, CronError> {
        let host = self.host();
        let body = self
            .fetch_page(&format!("{host}/viewtopic.php?t={}", it.topic_id))
            .await?;
        let Some(info) = parse_topic_html(&body, &self.loc) else {
            return Ok(None);
        };
        self.delay().await;
        let res = self
            .fetch(&format!("{host}/download/file.php?id={}", info.torrent_id))
            .await?;
        if res.status >= 400 {
            return Err(CronError::new(format!("torrent http {}", res.status)));
        }
        let magnet =
            torrent_to_magnet(&res.body).map_err(|e| CronError::new(format!("bencode: {e}")))?;
        Ok(build_torrent(&host, it, &info, &magnet, now))
    }

    /// `UpdateTasksParse`: страницы разделов до наибольшего `?start=` на первой
    /// странице списка. Страницы за последней убираются.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        let _serial = self.update_lock.lock().await;
        let mut found = Vec::new();
        for sec in SECTIONS {
            match self.fetch_page(&self.forum_url(sec, 0)).await {
                Ok(body) => found.push((sec, last_page_from_html(&body))),
                Err(e) => tracing::info!("anibelka: updatetasks f={} error: {e}", sec.id),
            }
        }
        let mut tasks = self.lock_tasks();
        for (sec, max_page) in found {
            let mut pages: BTreeMap<i64, Task> = tasks
                .get(sec.id)
                .into_iter()
                .flatten()
                .map(|t| (t.page, t.clone()))
                .collect();
            for pg in 0..=max_page {
                pages.entry(pg).or_insert_with(|| Task::new(pg));
            }
            let mut merged: Vec<Task> = pages.into_values().collect();
            let pruned = cycle::prune_task_pages(&mut merged, max_page);
            if pruned > 0 {
                tracing::info!(
                    "anibelka: updatetasksparse cat={} maxPage={max_page} pruned={pruned} remaining={}",
                    sec.id,
                    merged.len()
                );
            }
            tasks.insert(sec.id.to_string(), merged);
        }
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    /// `ParseAllTask`: все страницы задач, не пройденные в текущем цикле
    /// (`force` — все подряд).
    pub async fn parse_all_task(&self, force: bool) -> Result<&'static str, CronError> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work");
        };
        if self.lock_tasks().is_empty() {
            self.update_tasks_parse().await?;
        }
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let (cycle, pending_at_start, total, snapshot) = {
            let mut tasks = self.lock_tasks();
            let (c, pending) = cycle::begin_cycle(&path, &mut tasks, true);
            let total = cycle::slots_from_map(&mut tasks).0.len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (c, pending, total, tasks.clone())
        };

        let (mut processed, mut fetched, mut added, mut updated) = (0, 0, 0, 0);
        let (mut skipped, mut failed, mut errs) = (0, 0, 0);
        for (sec_id, list) in &snapshot {
            let Some(sec) = section_by_id(sec_id) else {
                continue;
            };
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle)) {
                    skipped += 1;
                    continue;
                }
                self.delay().await;
                let torrents = match self.parse_section_page(sec, task.page).await {
                    Ok((t, _)) => t,
                    Err(e) => {
                        tracing::info!(
                            "anibelka: parsealltask f={} page={} error: {e}",
                            sec.id,
                            task.page
                        );
                        self.settle(&cycle, sec.id, task.page, false);
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if torrents.is_empty() {
                    self.settle(&cycle, sec.id, task.page, true);
                    continue;
                }
                let n = torrents.len();
                let Ok(s) = self.save(torrents).await else {
                    errs += 1;
                    continue;
                };
                fetched += n;
                added += s.added;
                updated += s.updated;
                skipped += s.skipped;
                failed += s.failed;
                tracing::info!(
                    "anibelka: parsealltask f={} page={} torrents={n} added={} skipped={} failed={}",
                    sec.id,
                    task.page,
                    s.added,
                    s.skipped,
                    s.failed
                );
                self.settle(&cycle, sec.id, task.page, true);
            }
        }
        let pending_left = cycle::count_pending(&mut self.lock_tasks(), &cycle);
        tracing::info!(
            "anibelka: parsealltask done processed={processed} fetched={fetched} added={added} updated={updated} skipped={skipped} failed={failed} errors={errs} cycle={} pending={pending_at_start}->{pending_left}/{total}",
            cycle.cycle_id
        );
        Ok("ok")
    }

    /// `ParseLatest`: первые `pages` страниц каждого раздела — новое
    /// появляется на нулевой.
    pub async fn parse_latest(&self, pages: i64) -> Result<&'static str, CronError> {
        let Some(_latest) = RunFlag::try_take(&self.latest) else {
            return Ok("work");
        };
        let pages = if pages <= 0 { 1 } else { pages };
        let (mut processed, mut fetched, mut added, mut updated) = (0, 0, 0, 0);
        let (mut skipped, mut failed, mut errs) = (0, 0, 0);
        for sec in SECTIONS {
            for page in 0..pages {
                self.delay().await;
                let Ok((torrents, _)) = self.parse_section_page(sec, page).await else {
                    errs += 1;
                    continue;
                };
                processed += 1;
                if torrents.is_empty() {
                    continue;
                }
                let n = torrents.len();
                let Ok(s) = self.save(torrents).await else {
                    errs += 1;
                    continue;
                };
                fetched += n;
                added += s.added;
                updated += s.updated;
                skipped += s.skipped;
                failed += s.failed;
            }
        }
        tracing::info!(
            "anibelka: parselatest done processed={processed} fetched={fetched} added={added} updated={updated} skipped={skipped} failed={failed} errors={errs}"
        );
        Ok("ok")
    }

    /// `settle`: итог страницы в цикле. Неудача тратит бюджет страницы.
    fn settle(&self, c: &Cycle, sec_id: &str, page: i64, ok: bool) {
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(sec_id) {
            for t in list.iter_mut().filter(|t| t.page == page) {
                if cycle::note_attempt(TRACKER, t, Some(c), ok) && ok {
                    t.mark_today();
                }
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }
}

pub fn forum_url(host: &str, sec: Section, page: i64) -> String {
    if page <= 0 {
        format!("{host}/viewforum.php?f={}", sec.id)
    } else {
        format!(
            "{host}/viewforum.php?f={}&start={}",
            sec.id,
            page.wrapping_mul(TOPICS_PER_PAGE)
        )
    }
}

/// `parseListingHTML`: темы страницы списка. Закреплённые служебные темы
/// («Информация по разделу») без `[тега]` в начале и без торрента отбрасываются.
pub fn parse_listing_html(body: &str) -> Vec<ListingItem> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in ROW_TOPIC.captures_iter(body) {
        let title = strip_tags_and_collapse_spaces(&html_unescape(&m[2]));
        if title.is_empty() || !title.starts_with('[') {
            continue;
        }
        if !seen.insert(m[1].to_string()) {
            continue;
        }
        out.push(ListingItem {
            topic_id: m[1].to_string(),
            title,
        });
    }
    out
}

/// `strconv.Atoi` по строке цифр: переполнение — предел, как у Go.
fn atoi_digits(s: &str) -> i64 {
    s.parse().unwrap_or(i64::MAX)
}

/// `parseTopicHTML`: блок «Статистика раздачи» и ссылка на торрент.
pub fn parse_topic_html(body: &str, loc: &TimeZone) -> Option<TopicInfo> {
    let m = TORRENT_LINK.captures(body)?;
    let mut info = TopicInfo {
        torrent_id: m[1].to_string(),
        size_name: String::new(),
        sid: 0,
        pir: 0,
        create_time: gotime::ZERO,
    };
    if let Some(s) = SIZE.captures(body) {
        info.size_name = format!("{} {}", s[1].trim(), &s[2]);
    }
    if let Some(s) = SEED.captures(body) {
        info.sid = atoi_digits(&s[1]);
    }
    if let Some(s) = LEECH.captures(body) {
        info.pir = atoi_digits(&s[1]);
    }
    if let Some(s) = ADDED.captures(body) {
        info.create_time = parse_ru_date(&html_unescape(&s[1]), loc).unwrap_or(gotime::ZERO);
    }
    if info.create_time.is_zero() {
        info.create_time = GoTime::now();
    }
    Some(info)
}

/// `parseRuDate`: «23 июл 2026, 08:56» по времени `loc`. Не разобрано — `None`.
pub fn parse_ru_date(s: &str, loc: &TimeZone) -> Option<GoTime> {
    let s = s.replace('\u{a0}', " ");
    let s = SPACES.replace_all(&s, " ");
    let s = s.trim();
    let m = RU_DATE.captures(s)?;
    let day: i64 = m[1].parse().ok()?;
    let year: i64 = m[3].parse().ok()?;
    let key: String = ulov_filedb::gostr::to_lower(&m[2])
        .chars()
        .take(3)
        .collect();
    let month = RU_MONTHS.iter().position(|x| *x == key)? as i64 + 1;
    let (hour, minute): (i64, i64) = match (m.get(4), m.get(5)) {
        (Some(h), Some(mi)) => (h.as_str().parse().ok()?, mi.as_str().parse().ok()?),
        _ => (0, 0),
    };
    // time.Date нормализует выход за пределы (32 число — следующий месяц).
    crate::godate::date(year, month, day, hour, minute, loc)
}

/// `parseTitle`: (имя, оригинальное имя, год). После тега идут от одного до
/// четырёх названий через ` / `; оригинальное — первое латиницей без кириллицы.
pub fn parse_title(title: &str) -> (String, String, i64) {
    let year = YEAR
        .captures(title)
        .map_or(0, |m| m[1].parse().unwrap_or(0));
    let body = TAG.replace(title, "");
    let body = match body.find('[') {
        Some(i) => &body[..i],
        None => &body[..],
    };
    let parts: Vec<&str> = body.split(" / ").map(str::trim).collect();
    let name = parts[0].trim().to_string();
    let original = parts[1..]
        .iter()
        .find(|p| LATIN.is_match(p) && !CYRILLIC.is_match(p))
        .map_or(String::new(), |p| p.trim().to_string());
    (name, original, year)
}

/// `categoryTag`: тег вроде `[uni]`.
pub fn category_tag(title: &str) -> String {
    TAG.captures(title)
        .map_or(String::new(), |m| m[1].to_string())
}

/// `lastPageFromHTML`: наибольший `?start=` как номер страницы с нуля.
pub fn last_page_from_html(body: &str) -> i64 {
    PAGE_START
        .captures_iter(body)
        .filter_map(|m| m[1].parse::<i64>().ok())
        .fold(0, i64::max)
        / TOPICS_PER_PAGE
}

/// `buildTorrent`: запись как `TorrentRecord.ToMap` — пустые поля не пишутся.
/// Без имени или magnet — `None`.
pub fn build_torrent(
    host: &str,
    it: &ListingItem,
    info: &TopicInfo,
    magnet: &str,
    now: &str,
) -> Option<Torrent> {
    let (name, original, year) = parse_title(&it.title);
    if name.trim().is_empty() || magnet.trim().is_empty() {
        return None;
    }
    let mut t = Torrent::new();
    let mut put = |k: &str, v: Value| {
        let empty = match &v {
            Value::String(s) => s.is_empty(),
            Value::Number(n) => n.as_i64() == Some(0),
            _ => false,
        };
        if !empty {
            t.insert(k.into(), v);
        }
    };
    put("trackerName", TRACKER.into());
    put("types", json!(["anime"]));
    put(
        "url",
        format!("{host}/viewtopic.php?t={}", it.topic_id).into(),
    );
    put("title", it.title.clone().into());
    put("sid", info.sid.into());
    put("pir", info.pir.into());
    put("sizeName", info.size_name.clone().into());
    put("magnet", magnet.into());
    put(
        "createTime",
        gotime::format_rfc3339_nano(info.create_time).into(),
    );
    put("updateTime", now.into());
    put("_sn", search_name(&name).into());
    put(
        "_so",
        search_name(first_non_empty(&[&original, &name])).into(),
    );
    put("name", name.into());
    put("originalname", original.into());
    put("relased", year.into());
    Some(t)
}
