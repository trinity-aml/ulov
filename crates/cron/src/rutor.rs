//! rutor.is — открытый каталог с magnet-ссылками, порт `cron/rutor` из
//! jacred-go.
//!
//! Списки находятся по адресу `/browse/<page>/<category>/0/0`. Вход не
//! нужен: строка списка уже содержит всё, что попадает в базу.
//!
//! Отличие от Go: `parsealltask` и `parselatest` обходят карту задач по имени
//! раздела. В Go это обход `map`, поэтому порядок строк `parselatest` случаен.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, gostr, search_name};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, go_replace, html_unescape};
use crate::{CronError, Ctx, ParseResult, RunFlag};

pub const TRACKER: &str = "rutor";

/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// Разделы в порядке Go-массива `categories` (и операции `parse`).
pub const CATEGORIES: [&str; 11] = ["1", "5", "4", "16", "12", "6", "7", "10", "17", "13", "15"];

static ROW_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r#"<tr class="(?:gai|tum)">"#));
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[\n\r\t]+"));
static CLEANUP_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[\n\r\t\x{00A0} ]+"));
static FIRST_NAME_PART: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|/|\(|\|)"));

static CREATE_TIME: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)<td>([^<]+)</td><td(?:[^>]+)?><a class="downgif""#));
static URL_PATH: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)<a href="/(torrent/[^"]+)">"#));
static TITLE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)<a href="/torrent/[^"]+">([^<]+)</a>"#));
static SEED: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)<span class="green"><img [^>]+>&nbsp;([0-9]+)</span>"#));
static LEECH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)<span class="red">&nbsp;([0-9]+)</span>"#));
static SIZE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)<td align="right">([^<]+)</td>"#));
static MAGNET: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)href="(magnet:\?xt=[^"]+)""#));
static BROWSE_PAGE: LazyLock<Regex> = LazyLock::new(|| re(r#"href="/browse/([0-9]+)/[0-9]+/0/0""#));

static MOVIE_FULL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / ([^/]+) / ([^/\(]+) \(([0-9]{4})\)"));
static MOVIE_SHORT: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / ([^/\(]+) \(([0-9]{4})\)"));
static MUSIC_YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(]+) \(([0-9]{4})\)"));
static SERIAL_1: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / [^/]+ / [^/]+ / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static SERIAL_2: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / [^/]+ / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static SERIAL_3: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static MULT_SERIAL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) \[[^\]]+\] \(([0-9]{4})(\)|-)"));
static GEN_BRACKET_FULL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / ([^/]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static GEN_BRACKET_SHORT: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static GEN_SLASH_FULL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / ([^/]+) / ([^/\(]+) \(([0-9]{4})\)"));
static GEN_SLASH_SHORT: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / ([^/\(]+) \(([0-9]{4})\)"));
static GEN_NO_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static GEN_PLAIN_YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(]+) \(([0-9]{4})\)"));
static SINGLE_DIGIT_DATE: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]\."));

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`, как в Go.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    /// Не даёт двум `updatetasksparse` потерять изменения друг друга. Сеть
    /// при этом не держит обычный mutex задач.
    update_lock: tokio::sync::Mutex<()>,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            update_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.rutor.clone()
    }

    fn host(&self) -> String {
        self.settings()
            .host
            .trim()
            .trim_end_matches('/')
            .to_string()
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn delay(&self) {
        self.ctx.delay(self.settings().parse_delay).await;
    }

    async fn fetch_page_raw(&self, cat: &str, page: i64) -> Result<String, CronError> {
        let ts = self.settings();
        let host = ts.host.trim().trim_end_matches('/');
        let url = format!("{host}/browse/{page}/{cat}/0/0");
        self.ctx
            .fetcher
            .get(&url, &ts)
            .await
            .map(|r| r.text())
            .map_err(|e| CronError::new(e.to_string()))
    }

    pub async fn parse_page(&self, cat: &str, page: i64) -> Result<Vec<Torrent>, CronError> {
        let body = self.fetch_page_raw(cat, page).await?;
        Ok(parse_page_html(
            &self.host(),
            cat,
            &body,
            GoTime::now(),
            &self.ctx.local_zone(),
        ))
    }

    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        self.ctx.save(TRACKER, self.settings().log, torrents).await
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `Parse`: одна страница каждого из 11 разделов.
    pub async fn parse(&self, page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.host().is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }

        let mut res = ParseResult::with_status("ok");
        let mut per_category = BTreeMap::new();
        for (idx, cat) in CATEGORIES.iter().enumerate() {
            if idx > 0 {
                self.delay().await;
            }
            let items = match self.parse_page(cat, page).await {
                Ok(items) => items,
                Err(e) => return Err((res, e)),
            };
            let n = items.len();
            res.fetched += n;
            per_category.insert((*cat).to_string(), n);
            if items.is_empty() {
                continue;
            }
            let saved = match self.save(items).await {
                Ok(saved) => saved,
                Err(e) => return Err((res, e)),
            };
            res.add(saved);
            tracing::info!(
                "rutor: cat={cat} fetched={n} added={} skipped={} failed={}",
                saved.added,
                saved.skipped,
                saved.failed
            );
        }
        res.by_category = Some(Box::new(per_category));
        tracing::info!(
            "rutor: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `UpdateTasksParse`: страницы 0..последняя из пейджера каждого раздела.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        let _update = self.update_lock.lock().await;
        let mut found = Vec::new();
        for cat in CATEGORIES {
            let body = match self.fetch_page_raw(cat, 0).await {
                Ok(body) => body,
                Err(_) => continue,
            };
            let max_page = max_browse_page(&body);
            found.push((cat, max_page));
        }

        let mut tasks = self.lock_tasks();
        for (cat, max_page) in found {
            let mut pages: BTreeMap<i64, Task> = tasks
                .get(cat)
                .into_iter()
                .flatten()
                .map(|t| (t.page, t.clone()))
                .collect();
            for page in 0..=max_page {
                pages.entry(page).or_insert_with(|| Task {
                    update_time: NEVER.into(),
                    ..Task::new(page)
                });
            }
            let mut merged: Vec<Task> = pages.into_values().collect();
            let pruned = cycle::prune_task_pages(&mut merged, max_page);
            if pruned > 0 {
                tracing::info!(
                    "rutor: updatetasksparse cat={cat} maxPage={max_page} pruned={pruned} remaining={}",
                    merged.len()
                );
            }
            tasks.insert(cat.to_string(), merged);
        }
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    /// Итог страницы в цикле. Неудача тратит её бюджет; успех ещё ставит
    /// сегодняшнюю полночь в местной зоне (`time.Local`).
    fn settle(&self, cycle_state: &Cycle, cat: &str, page: i64, ok: bool) {
        let zone = self.ctx.local_zone();
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for task in list.iter_mut().filter(|t| t.page == page) {
                if cycle::note_attempt(TRACKER, task, Some(cycle_state), ok) && ok {
                    task.mark_today_in(&zone);
                }
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    fn mark_today(&self, cat: &str, page: i64, ignore_save_error: bool) -> Result<(), CronError> {
        let zone = self.ctx.local_zone();
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for task in list.iter_mut().filter(|t| t.page == page) {
                task.mark_today_in(&zone);
            }
        }
        match self.save_tasks(&tasks) {
            Err(_) if ignore_save_error => Ok(()),
            result => result,
        }
    }

    /// `ParseAllTask`: все страницы текущего цикла. Как в Go, цикл открывается
    /// до начального заполнения пустой карты задач.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };

        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let zone = self.ctx.local_zone();
        let (cycle_state, pending_at_start, total, mut snapshot) = {
            let mut tasks = self.lock_tasks();
            let (state, pending) = cycle::begin_cycle_with(&path, &mut tasks, true, |task| {
                cycle::updated_today_go(task, &zone)
            });
            let total = cycle::slots_from_map(&mut tasks).0.len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (state, pending, total, tasks.clone())
        };

        if snapshot.is_empty() {
            tracing::info!("rutor: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
            snapshot = self.lock_tasks().clone();
        }

        let total_pages: usize = snapshot.values().map(Vec::len).sum();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &snapshot {
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle_state)) {
                    sum.skipped += 1;
                    continue;
                }
                self.delay().await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!(
                            "rutor: parsealltask cat={cat} page={} error: {e}",
                            task.page
                        );
                        self.settle(&cycle_state, cat, task.page, false);
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "rutor: parsealltask cat={cat} page={} empty (settling)",
                        task.page
                    );
                    self.settle(&cycle_state, cat, task.page, true);
                    continue;
                }
                let n = items.len();
                let saved = match self.save(items).await {
                    Ok(saved) => saved,
                    Err(e) => {
                        tracing::info!(
                            "rutor: parsealltask cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(saved);
                tracing::info!(
                    "rutor: parsealltask cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    saved.added,
                    saved.skipped,
                    saved.failed
                );
                self.settle(&cycle_state, cat, task.page, true);
            }
        }
        let pending_left = cycle::count_pending(&mut self.lock_tasks(), &cycle_state);
        tracing::info!(
            "rutor: parsealltask done processed={processed}/{total_pages} fetched={} added={} updated={} skipped={} failed={} errors={errs} cycle={} pending={pending_at_start}->{pending_left}/{total}",
            sum.fetched,
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed,
            cycle_state.cycle_id
        );
        Ok("ok".into())
    }

    /// `ParseLatest`: первые `pages` страниц каждого раздела. Ответ — строки
    /// `<раздел> - <страница>` для непустых успешно сохранённых страниц.
    pub async fn parse_latest(&self, pages: i64) -> Result<String, CronError> {
        let Some(_latest) = RunFlag::try_take(&self.latest) else {
            return Ok("work".into());
        };
        let pages = if pages <= 0 { 5 } else { pages };
        let mut snapshot = self.lock_tasks().clone();
        if snapshot.is_empty() {
            self.update_tasks_parse().await?;
            snapshot = self.lock_tasks().clone();
        }

        let mut lines = Vec::new();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &mut snapshot {
            list.sort_by_key(|t| t.page);
            for task in list
                .iter()
                .take(usize::try_from(pages).unwrap_or(usize::MAX))
            {
                self.delay().await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!(
                            "rutor: parselatest cat={cat} page={} error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "rutor: parselatest cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    self.mark_today(cat, task.page, true)?;
                    continue;
                }
                let n = items.len();
                let saved = match self.save(items).await {
                    Ok(saved) => saved,
                    Err(e) => {
                        tracing::info!(
                            "rutor: parselatest cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(saved);
                tracing::info!(
                    "rutor: parselatest cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    saved.added,
                    saved.skipped,
                    saved.failed
                );
                self.mark_today(cat, task.page, false)?;
                lines.push(format!("{cat} - {}", task.page));
            }
        }
        tracing::info!(
            "rutor: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            sum.fetched,
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        if lines.is_empty() {
            return Ok("ok".into());
        }
        Ok(lines.join("\n") + "\n")
    }
}

/// Поле строки: первая группа, один раз разэкранированная, с пробелами как у
/// `cleanupSpaceRe` в Go.
fn find(re: &Regex, row: &str) -> String {
    let Some(value) = re.captures(row).and_then(|c| c.get(1)) else {
        return String::new();
    };
    let value = html_unescape(value.as_str().trim()).replace('\0', " ");
    CLEANUP_SPACE.replace_all(&value, " ").trim().to_string()
}

/// `parsePageHTML`.
pub fn parse_page_html(
    host: &str,
    cat: &str,
    body: &str,
    now: GoTime,
    local: &TimeZone,
) -> Vec<Torrent> {
    let cleaned = WHITESPACE.replace_all(body, "");
    let mut out = Vec::new();
    for row in ROW_SPLIT.split(&cleaned).skip(1) {
        if row.trim().is_empty() || !row.contains("magnet:?xt=urn") {
            continue;
        }
        let Some(create_time) = parse_create_time(&find(&CREATE_TIME, row), local) else {
            continue;
        };
        let url_path = find(&URL_PATH, row);
        let title = find(&TITLE, row);
        let sid = find(&SEED, row);
        let pir = find(&LEECH, row);
        let size_name = find(&SIZE, row);
        let magnet = find(&MAGNET, row);
        if [&url_path, &title, &sid, &pir, &size_name, &magnet]
            .iter()
            .any(|v| v.is_empty())
            || gostr::to_lower(&title).contains("трейлер")
            || (cat == "17" && !title.contains(" UKR"))
            || title.contains(" КПК")
        {
            continue;
        }

        let (mut name, original, relased) = parse_title(cat, &title);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        let types = types_for_category(cat);
        if name.trim().is_empty() || types.is_empty() {
            continue;
        }
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: types.iter().map(|v| (*v).to_string()).collect(),
                url: format!(
                    "{}/{}",
                    host.trim_end_matches('/'),
                    url_path.trim_start_matches('/')
                ),
                title,
                sid: atoi(&sid),
                pir: atoi(&pir),
                size_name,
                magnet,
                create_time: gotime::format_rfc3339_nano(create_time),
                update_time: gotime::format_rfc3339_nano(now),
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

fn atoi(digits: &str) -> i64 {
    digits.trim().parse().unwrap_or(i64::MAX)
}

fn max_browse_page(body: &str) -> i64 {
    BROWSE_PAGE
        .captures_iter(body)
        .filter_map(|c| c.get(1)?.as_str().parse::<i64>().ok())
        .max()
        .unwrap_or(0)
}

/// Замены `parseCreateTime`, в порядке Go: сокращения с точкой (C#),
/// без точки (rutor сейчас: «14 Мар 26»), английские полные и сокращённые.
const MONTHS: [(&str, &str); 47] = [
    (" янв. ", ".01."),
    (" февр. ", ".02."),
    (" март ", ".03."),
    (" апр. ", ".04."),
    (" май ", ".05."),
    (" июнь ", ".06."),
    (" июль ", ".07."),
    (" авг. ", ".08."),
    (" сент. ", ".09."),
    (" окт. ", ".10."),
    (" нояб. ", ".11."),
    (" дек. ", ".12."),
    (" янв ", ".01."),
    (" фев ", ".02."),
    (" мар ", ".03."),
    (" апр ", ".04."),
    (" май ", ".05."),
    (" июн ", ".06."),
    (" июл ", ".07."),
    (" авг ", ".08."),
    (" сен ", ".09."),
    (" окт ", ".10."),
    (" ноя ", ".11."),
    (" дек ", ".12."),
    (" january ", ".01."),
    (" february ", ".02."),
    (" march ", ".03."),
    (" april ", ".04."),
    (" may ", ".05."),
    (" june ", ".06."),
    (" july ", ".07."),
    (" august ", ".08."),
    (" september ", ".09."),
    (" october ", ".10."),
    (" november ", ".11."),
    (" december ", ".12."),
    (" jan ", ".01."),
    (" feb ", ".02."),
    (" mar ", ".03."),
    (" apr ", ".04."),
    (" jun ", ".06."),
    (" jul ", ".07."),
    (" aug ", ".08."),
    (" sep ", ".09."),
    (" oct ", ".10."),
    (" nov ", ".11."),
    (" dec ", ".12."),
];

/// `parseCreateTime`: `ДД.ММ.ГГ` после замены русских/английских месяцев,
/// полночь в `time.Local`.
pub fn parse_create_time(value: &str, local: &TimeZone) -> Option<GoTime> {
    let value = go_replace(&format!(" {} ", gostr::to_lower(value.trim())), &MONTHS);
    let mut value = value.trim().to_string();
    if SINGLE_DIGIT_DATE.is_match(&value) {
        value.insert(0, '0');
    }
    let bytes = value.as_bytes();
    if bytes.len() != 8
        || bytes[2] != b'.'
        || bytes[5] != b'.'
        || !bytes[0..2].iter().all(u8::is_ascii_digit)
        || !bytes[3..5].iter().all(u8::is_ascii_digit)
        || !bytes[6..8].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let day: i8 = value[0..2].parse().ok()?;
    let month: i8 = value[3..5].parse().ok()?;
    let short_year: i16 = value[6..8].parse().ok()?;
    let year = if short_year >= 69 {
        1900 + short_year
    } else {
        2000 + short_year
    };
    jiff::civil::Date::new(year, month, day).ok()?;
    crate::godate::date(
        i64::from(year),
        i64::from(month),
        i64::from(day),
        0,
        0,
        local,
    )
}

fn group(captures: &regex::Captures<'_>, index: usize) -> String {
    captures
        .get(index)
        .map_or("", |m| m.as_str())
        .trim()
        .to_string()
}

fn year(captures: &regex::Captures<'_>, index: usize) -> i64 {
    captures
        .get(index)
        .map_or(0, |m| m.as_str().trim().parse().unwrap_or(0))
}

/// `parseTitle`: имя, оригинальное имя и год по правилам раздела.
pub fn parse_title(cat: &str, title: &str) -> (String, String, i64) {
    let movie = |re: &Regex, original: usize, y: usize| {
        re.captures(title)
            .map(|c| (group(&c, 1), group(&c, original), year(&c, y)))
    };
    let no_original = |re: &Regex, y: usize| {
        re.captures(title)
            .map(|c| (group(&c, 1), String::new(), year(&c, y)))
    };
    let found = match cat {
        "1" | "17" => movie(&MOVIE_FULL, 3, 4).or_else(|| movie(&MOVIE_SHORT, 2, 3)),
        "5" => no_original(&MUSIC_YEAR, 2),
        "4" => movie(&SERIAL_1, 2, 3)
            .or_else(|| movie(&SERIAL_2, 2, 3))
            .or_else(|| movie(&SERIAL_3, 2, 3)),
        "16" => no_original(&MULT_SERIAL, 2),
        "12" | "6" | "7" | "10" | "15" | "13" => {
            let brackets = title.contains('[') && title.contains(']');
            if title.contains(" / ") {
                if brackets {
                    movie(&GEN_BRACKET_FULL, 3, 4).or_else(|| movie(&GEN_BRACKET_SHORT, 2, 3))
                } else {
                    movie(&GEN_SLASH_FULL, 3, 4).or_else(|| movie(&GEN_SLASH_SHORT, 2, 3))
                }
            } else if brackets {
                no_original(&GEN_NO_BRACKET, 2)
            } else {
                no_original(&GEN_PLAIN_YEAR, 2)
            }
        }
        _ => None,
    };
    found.unwrap_or_default()
}

/// `typesForCategory`.
pub fn types_for_category(cat: &str) -> &'static [&'static str] {
    match cat {
        "1" | "5" | "17" => &["movie"],
        "4" | "16" => &["serial"],
        "12" => &["docuserial", "documovie"],
        "6" | "15" => &["tvshow"],
        "7" => &["multfilm", "multserial"],
        "10" => &["anime"],
        "13" => &["sport"],
        _ => &[],
    }
}

fn fallback_name(title: &str) -> String {
    FIRST_NAME_PART
        .splitn(title, 2)
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

#[cfg(test)]
#[path = "rutor_tests.rs"]
mod tests;
