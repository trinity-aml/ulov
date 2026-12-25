//! ultradox — открытый каталог студии озвучки, порт `cron/ultradox` из
//! jacred-go.
//!
//! - Вход не нужен. Список раздела (`/<раздел>/`, `/<раздел>/page/N/`)
//!   даёт дату, название и ссылку на страницу раздачи; magnet в списке —
//!   заглушка с пустым хешем. Поэтому за каждой строкой качается страница
//!   раздачи, и каждый magnet на ней (качество) становится своей записью.
//! - Запросы идут с заголовками перехода из поисковика (`Referer` Google):
//!   ultradox.onl без них отвечает 503. Настроенный хост (ultradox.vip)
//!   отвечает 307 на зеркало с номером, и редирект проходится.
//! - Адрес записи строится от [`RECORD_HOST`], а не от настроенного хоста:
//!   смена хоста иначе переписала бы адреса всех раздач.
//! - Даты списка — в Europe/Moscow, включая «Сегодня» и «Вчера»; отметки
//!   задач — в местной зоне процесса.
//! - Задачи — страницы с 1 (`/page/1/`), пейджер читается с корня раздела.
//!   Обрезка задач за последней страницей — только если корень оказался
//!   списком (`PruneTaskPagesIfRead`).
//!
//! Отличия от Go:
//! - Разделы в `parsealltask` и `parselatest` обходятся по имени; в Go это
//!   обход карты, и порядок строк ответа `parselatest` случаен.
//! - `updatetasksparse` не держит замок задач, пока качает корни разделов;
//!   в Go `parse` в это время ждёт.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::FetchOptions;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, gostr, search_name};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, html_unescape, strip_tags_and_collapse_spaces};
use crate::{CronError, Ctx, ParseResult, RunFlag};

pub const TRACKER: &str = "ultradox";

/// Хост в адресах записей. Не следует за настроенным: смена хоста — это
/// миграция адресов, а не правка конфига (в базе уже лежат `ultradox.onl`).
pub const RECORD_HOST: &str = "https://ultradox.onl";

/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// Firefox, пришедший из поисковика (`browserUA`).
pub const BROWSER_UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:153.0) Gecko/20100101 Firefox/153.0";

/// `browserHeaders`. `Accept-Encoding` нет нарочно: его ставит клиент.
pub const BROWSER_HEADERS: [(&str, &str); 10] = [
    (
        "Accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    ),
    ("Accept-Language", "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7"),
    ("Cache-Control", "no-cache"),
    ("Pragma", "no-cache"),
    ("Referer", "https://www.google.com/"),
    ("Sec-Fetch-Dest", "document"),
    ("Sec-Fetch-Mode", "navigate"),
    ("Sec-Fetch-Site", "cross-site"),
    ("Sec-Fetch-User", "?1"),
    ("Upgrade-Insecure-Requests", "1"),
];

/// Раздел сайта и типы его записей.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section {
    pub path: &'static str,
    pub types: &'static [&'static str],
}

/// Разделы в порядке Go-массива `sections` (и операции `parse`).
pub const SECTIONS: [Section; 6] = [
    Section {
        path: "serial-hd",
        types: &["serial"],
    },
    Section {
        path: "hd",
        types: &["movie"],
    },
    Section {
        path: "rufilm",
        types: &["movie"],
    },
    Section {
        path: "camrip",
        types: &["movie"],
    },
    Section {
        path: "webrips",
        types: &["movie"],
    },
    Section {
        path: "anime",
        types: &["anime"],
    },
];

static ROW_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<tr>\s*<td class="torrent-table-date">"#));
static ROW_DATE: LazyLock<Regex> = LazyLock::new(|| re(r"^([^<]+)</td>"));
static ROW_TIME: LazyLock<Regex> = LazyLock::new(|| re(r"([0-9]{2}):([0-9]{2})"));
static ROW_DETAIL_LINK: LazyLock<Regex> = LazyLock::new(|| {
    re(r##"(?is)<td class="torrent-table-href">\s*<a[^>]+href="([^"#]+)"[^>]*>([\s\S]*?)</a>"##)
});
static ROW_IMDB: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?is)<span\s+data-clipboard-text="https://www\.imdb\.com/title/(tt[0-9]+)/?""#)
});
static ROW_SPAN_QUALITY: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<span[^>]*style="font-weight:\s*bold;?"[^>]*>([\s\S]*?)</span>"#));
static ROW_TAGS: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<[^>]+>"));
static DETAIL_MAGNET: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)magnet:\?xt=urn:btih:([A-Fa-f0-9]+)&xl=([0-9]+)&dn=([^&"<\s]+)"#));
static PAGE_NUM: LazyLock<Regex> = LazyLock::new(|| re(r"/page/([0-9]+)/"));
static TITLE_YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"\(([0-9]{4})\)"));
static TITLE_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^([^(\[]+)"));
static TITLE_SEASON: LazyLock<Regex> = LazyLock::new(|| re(r"\(\s*\d+\s*(?:-\s*\d+\s*)?сезон"));
static DETAIL_YEAR: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?is)itemprop="copyrightYear"[^>]*>\s*<span>[^<]*</span>\s*([0-9]{4})"#)
});
static DN_YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:19|20)\d{2}"));
static DN_SEASON: LazyLock<Regex> = LazyLock::new(|| re(r"^[Ss]\d{1,2}(?:[Ee]\d{1,3})?$"));
static DN_RES: LazyLock<Regex> = LazyLock::new(|| re(r"^\d{3,4}[pP]$"));
static QUALITY_RES: LazyLock<Regex> = LazyLock::new(|| re(r"([0-9]{3,4})[pP]"));

/// Метки источника, кодека и контейнера, на которых кончается название в
/// имени файла (`dnStopTokens`).
const DN_STOP_TOKENS: [&str; 22] = [
    "bdrip",
    "webrip",
    "webdl",
    "web-dl",
    "web-dlrip",
    "hdrip",
    "dvdrip",
    "camrip",
    "telecine",
    "ts",
    "hdtv",
    "bluray",
    "proper",
    "repack",
    "avi",
    "mkv",
    "mp4",
    "x264",
    "x265",
    "h264",
    "h265",
    "hevc",
];

/// Строка списка (`listingItem`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingItem {
    pub create_time: GoTime,
    pub detail_url: String,
    pub title: String,
    pub imdb: String,
}

/// Что добавляет страница раздачи ко всем её вариантам (`detailInfo`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetailInfo {
    pub year: i64,
    pub original: String,
}

/// Один magnet страницы раздачи (`magnetVariant`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MagnetVariant {
    pub hash: String,
    pub bytes: i64,
    pub dn: String,
    pub magnet: String,
    pub quality: String,
}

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
        self.ctx.config().trackers.ultradox.clone()
    }

    /// Настроенный хост без `/` в конце (`strings.TrimRight`).
    fn host(&self) -> String {
        self.settings().host.trim_end_matches('/').to_string()
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn delay(&self) {
        self.ctx.delay(self.settings().parse_delay).await;
    }

    /// `fetchPage`: GET с заголовками перехода из поисковика. Ответ 400 и
    /// выше — ошибка, а не пустая страница.
    async fn fetch_page(&self, url: &str) -> Result<String, CronError> {
        let ts = self.settings();
        let opts = FetchOptions {
            user_agent: BROWSER_UA.into(),
            extra_headers: BROWSER_HEADERS
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            ..FetchOptions::default()
        };
        let res = self
            .ctx
            .fetcher
            .request(url, &ts, opts)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if res.status >= 400 {
            return Err(CronError::new(format!("http {}", res.status)));
        }
        Ok(res.text())
    }

    /// `fetchSectionPage`: страница 0 и меньше — корень раздела.
    async fn fetch_section_page(
        &self,
        sec: &Section,
        page: i64,
    ) -> Result<Vec<ListingItem>, CronError> {
        let host = self.host();
        let url = if page <= 0 {
            format!("{host}/{}/", sec.path)
        } else {
            format!("{host}/{}/page/{page}/", sec.path)
        };
        let body = self.fetch_page(&url).await?;
        Ok(parse_listing_html(
            &body,
            &moscow(&self.ctx.local_zone()),
            jiff::Timestamp::now(),
        ))
    }

    /// `fetchDetail`: страница раздачи по адресу из списка (относительный —
    /// от настроенного хоста).
    async fn fetch_detail(
        &self,
        path: &str,
    ) -> Result<(Vec<MagnetVariant>, DetailInfo), CronError> {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}/{}", self.host(), path.trim_start_matches('/'))
        };
        let body = self.fetch_page(&url).await?;
        Ok(parse_detail_html(&body))
    }

    /// `expandToTorrents`: страница раздачи каждой строки (с паузой перед
    /// каждой) и запись на каждый её magnet. Страница с ошибкой пропускается.
    async fn expand(&self, sec: &Section, items: &[ListingItem]) -> Vec<Torrent> {
        let now = gotime::format_rfc3339_nano(GoTime::now());
        let mut out = Vec::new();
        for it in items {
            self.delay().await;
            let (variants, info) = match self.fetch_detail(&it.detail_url).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::info!("ultradox: detail {} error: {e} (skipping)", it.detail_url);
                    continue;
                }
            };
            out.extend(
                variants
                    .iter()
                    .filter_map(|v| build_torrent(RECORD_HOST, sec, it, v, &info, &now)),
            );
        }
        out
    }

    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        self.ctx.save(TRACKER, self.settings().log, torrents).await
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `Parse`: страница `page` каждого раздела. Раздел с ошибкой
    /// пропускается; `by_category` — записей по разделам, которые ответили.
    pub async fn parse(&self, page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.settings().host.trim().is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }

        let mut res = ParseResult::with_status("ok");
        let mut per_category = BTreeMap::new();
        for (idx, sec) in SECTIONS.iter().enumerate() {
            if idx > 0 {
                self.delay().await;
            }
            let items = match self.fetch_section_page(sec, page).await {
                Ok(items) => items,
                Err(e) => {
                    tracing::info!(
                        "ultradox: section {} page {page} error: {e} (continuing)",
                        sec.path
                    );
                    continue;
                }
            };
            let torrents = self.expand(sec, &items).await;
            let n = torrents.len();
            res.fetched += n;
            per_category.insert(sec.path.to_string(), n);
            if torrents.is_empty() {
                continue;
            }
            let saved = match self.save(torrents).await {
                Ok(saved) => saved,
                Err(e) => {
                    res.by_category = Some(Box::new(per_category));
                    return Err((res, e));
                }
            };
            res.add(saved);
            tracing::info!(
                "ultradox: section={} page={page} listing={} torrents={n} added={} skipped={} failed={}",
                sec.path,
                items.len(),
                saved.added,
                saved.skipped,
                saved.failed
            );
        }
        res.by_category = Some(Box::new(per_category));
        tracing::info!(
            "ultradox: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `UpdateTasksParse`: страницы 1..последняя по пейджеру корня каждого
    /// раздела.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        let _update = self.update_lock.lock().await;
        let host = self.host();
        let mut found = Vec::new();
        for sec in &SECTIONS {
            let body = match self.fetch_page(&format!("{host}/{}/", sec.path)).await {
                Ok(body) => body,
                Err(e) => {
                    tracing::info!("ultradox: updatetasks {} error: {e}", sec.path);
                    continue;
                }
            };
            found.push((sec.path, max_page(&body), page_is_a_listing(&body)));
        }

        let mut tasks = self.lock_tasks();
        for (path, max_page, is_listing) in found {
            let mut pages: BTreeMap<i64, Task> = tasks
                .get(path)
                .into_iter()
                .flatten()
                .map(|t| (t.page, t.clone()))
                .collect();
            for page in 1..=max_page {
                pages.entry(page).or_insert_with(|| Task {
                    update_time: NEVER.into(),
                    ..Task::new(page)
                });
            }
            let mut merged: Vec<Task> = pages.into_values().collect();
            // `PruneTaskPagesIfRead`: пейджер, прочитанный не со списка
            // (челлендж, заглушка), обрезать задачи не может.
            let pruned = if is_listing {
                cycle::prune_task_pages(&mut merged, max_page)
            } else {
                0
            };
            if pruned > 0 {
                tracing::info!(
                    "ultradox: updatetasksparse section={path} maxPage={max_page} pruned={pruned} remaining={}",
                    merged.len()
                );
            }
            tasks.insert(path.to_string(), merged);
        }
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    /// Итог страницы в цикле. Неудача тратит её бюджет; успех ещё ставит
    /// сегодняшнюю полночь в местной зоне (`time.Local`).
    fn settle(&self, cycle_state: &Cycle, path: &str, page: i64, ok: bool) {
        let zone = self.ctx.local_zone();
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(path) {
            for task in list.iter_mut().filter(|t| t.page == page) {
                if cycle::note_attempt(TRACKER, task, Some(cycle_state), ok) && ok {
                    task.mark_today_in(&zone);
                }
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    /// `markPageToday`; ошибка записи файла задач не мешает обходу.
    fn mark_page_today(&self, path: &str, page: i64) {
        let zone = self.ctx.local_zone();
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(path) {
            for task in list.iter_mut().filter(|t| t.page == page) {
                task.mark_today_in(&zone);
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    /// `ParseAllTask`: все страницы текущего цикла. Пустая карта задач
    /// сначала заполняется, и только потом открывается цикл.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        if self.lock_tasks().is_empty() {
            self.update_tasks_parse().await?;
        }

        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let zone = self.ctx.local_zone();
        let (cycle_state, pending_at_start, total, snapshot) = {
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

        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (path, list) in &snapshot {
            let Some(sec) = section_by_path(path) else {
                continue;
            };
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle_state)) {
                    sum.skipped += 1;
                    continue;
                }
                self.delay().await;
                let items = match self.fetch_section_page(sec, task.page).await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!(
                            "ultradox: parsealltask {path} page={} error: {e}",
                            task.page
                        );
                        self.settle(&cycle_state, path, task.page, false);
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                let torrents = self.expand(sec, &items).await;
                if torrents.is_empty() {
                    self.settle(&cycle_state, path, task.page, true);
                    continue;
                }
                let n = torrents.len();
                let saved = match self.save(torrents).await {
                    Ok(saved) => saved,
                    Err(e) => {
                        tracing::info!(
                            "ultradox: parsealltask {path} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(saved);
                tracing::info!(
                    "ultradox: parsealltask {path} page={} torrents={n} added={} skipped={} failed={}",
                    task.page,
                    saved.added,
                    saved.skipped,
                    saved.failed
                );
                self.settle(&cycle_state, path, task.page, true);
            }
        }
        let pending_left = cycle::count_pending(&mut self.lock_tasks(), &cycle_state);
        tracing::info!(
            "ultradox: parsealltask done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs} cycle={} pending={pending_at_start}->{pending_left}/{total}",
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
        for (path, list) in &mut snapshot {
            let Some(sec) = section_by_path(path) else {
                continue;
            };
            list.sort_by_key(|t| t.page);
            for task in list
                .iter()
                .take(usize::try_from(pages).unwrap_or(usize::MAX))
            {
                self.delay().await;
                let items = match self.fetch_section_page(sec, task.page).await {
                    Ok(items) => items,
                    Err(_) => {
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                let torrents = self.expand(sec, &items).await;
                if torrents.is_empty() {
                    self.mark_page_today(path, task.page);
                    continue;
                }
                let n = torrents.len();
                let saved = match self.save(torrents).await {
                    Ok(saved) => saved,
                    Err(_) => {
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(saved);
                lines.push(format!("{path} - {}", task.page));
                self.mark_page_today(path, task.page);
            }
        }
        tracing::info!(
            "ultradox: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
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

/// Зона дат списка (`time.LoadLocation("Europe/Moscow")`; без базы зон —
/// местная зона процесса, как в Go).
pub fn moscow(fallback: &TimeZone) -> TimeZone {
    TimeZone::get("Europe/Moscow").unwrap_or_else(|_| fallback.clone())
}

pub fn section_by_path(path: &str) -> Option<&'static Section> {
    SECTIONS.iter().find(|s| s.path == path)
}

/// Наибольший `/page/N/` на странице, не меньше 1. Число, которое не
/// помещается в `int`, пропускается (`strconv.Atoi` с ошибкой).
pub fn max_page(body: &str) -> i64 {
    PAGE_NUM
        .captures_iter(body)
        .filter_map(|c| c[1].parse::<i64>().ok())
        .fold(1, i64::max)
}

/// Тело — список: в нём есть строка таблицы раздач. Отдельная от пейджера
/// улика для обрезки задач.
pub fn page_is_a_listing(body: &str) -> bool {
    ROW_SPLIT.is_match(body)
}

/// `parseListingHTML`. `now` — для «Сегодня» и «Вчера».
pub fn parse_listing_html(body: &str, loc: &TimeZone, now: jiff::Timestamp) -> Vec<ListingItem> {
    let mut out = Vec::new();
    for row in ROW_SPLIT.split(body).skip(1) {
        let row = row.trim();
        if row.is_empty() {
            continue;
        }
        let Some(date) = ROW_DATE.captures(row) else {
            continue;
        };
        let Some(create_time) = parse_row_date(date[1].trim(), loc, now) else {
            continue;
        };
        let Some(link) = ROW_DETAIL_LINK.captures(row) else {
            continue;
        };
        let detail_url = html_unescape(&link[1]).trim().to_string();
        if detail_url.is_empty() {
            continue;
        }
        let title = flatten_title(&link[2]);
        if title.is_empty() {
            continue;
        }
        let imdb = ROW_IMDB
            .captures(row)
            .map_or_else(String::new, |c| c[1].to_string());
        out.push(ListingItem {
            create_time,
            detail_url,
            title,
            imdb,
        });
    }
    out
}

/// `parseRowDate`: «02-04-2025, 14:32» в `loc`, «Сегодня, 13:31» и
/// «Вчера, 22:05». Остальное — `None`, строка пропускается.
pub fn parse_row_date(s: &str, loc: &TimeZone, now: jiff::Timestamp) -> Option<GoTime> {
    if let Some(t) = parse_absolute_date(s, loc)
        && !t.is_zero()
    {
        return Some(t);
    }
    let shift = if s.starts_with("Сегодня") {
        0
    } else if s.starts_with("Вчера") {
        -1
    } else {
        return None;
    };
    let hm = ROW_TIME.captures(s)?;
    let hour: i64 = hm[1].parse().ok()?;
    let minute: i64 = hm[2].parse().ok()?;
    let today = now.to_zoned_datetime(loc.clone()).date();
    crate::godate::date(
        i64::from(today.year()),
        i64::from(today.month()),
        i64::from(today.day()) + shift,
        hour,
        minute,
        loc,
    )
}

/// `time.ParseInLocation("02-01-2006, 15:04", s, loc)`: день, месяц и
/// минута — ровно две цифры, год — четыре, час — одна или две; пробел
/// шаблона — сколько угодно пробелов; хвоста быть не должно.
fn parse_absolute_date(s: &str, loc: &TimeZone) -> Option<GoTime> {
    let (day, rest) = digits(s, 2, 2)?;
    let rest = rest.strip_prefix('-')?;
    let (month, rest) = digits(rest, 2, 2)?;
    let rest = rest.strip_prefix('-')?;
    let (year, rest) = digits(rest, 4, 4)?;
    let rest = rest.strip_prefix(',')?;
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    let rest = rest.trim_start_matches(' ');
    let (hour, rest) = digits(rest, 1, 2)?;
    let rest = rest.strip_prefix(':')?;
    let (minute, rest) = digits(rest, 2, 2)?;
    if !rest.is_empty() {
        return None;
    }
    if !(1..=12).contains(&month) || !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let first = jiff::civil::Date::new(i16::try_from(year).ok()?, month as i8, 1).ok()?;
    if day < 1 || day > i64::from(first.days_in_month()) {
        return None;
    }
    crate::godate::date(year, month, day, hour, minute, loc)
}

/// Число из `min..=max` ASCII-цифр в начале `s` (берётся сколько есть, не
/// больше `max`).
fn digits(s: &str, min: usize, max: usize) -> Option<(i64, &str)> {
    let n = s.bytes().take(max).take_while(u8::is_ascii_digit).count();
    if n < min {
        return None;
    }
    Some((s[..n].parse().ok()?, &s[n..]))
}

/// `flattenTitle`: текст ссылки без тегов, а жирная метка качества — в
/// конце через пробел.
pub fn flatten_title(raw: &str) -> String {
    let span = ROW_SPAN_QUALITY
        .captures(raw)
        .and_then(|c| c.get(1))
        .map_or("", |m| m.as_str());
    let mut main = html_unescape(&ROW_TAGS.replace_all(raw, " "));
    if !span.is_empty() {
        let quality = html_unescape(&ROW_TAGS.replace_all(span, ""));
        main = main.replace(&quality, "");
        main = format!("{} {quality}", main.trim());
    }
    strip_tags_and_collapse_spaces(&main)
}

/// Варианты magnet и год страницы раздачи (разбор из `fetchDetail`).
pub fn parse_detail_html(body: &str) -> (Vec<MagnetVariant>, DetailInfo) {
    let mut info = DetailInfo::default();
    if let Some(c) = DETAIL_YEAR.captures(body) {
        info.year = c[1].parse().unwrap_or(0);
    }
    let mut out: Vec<MagnetVariant> = Vec::new();
    let mut seen = HashSet::new();
    for c in DETAIL_MAGNET.captures_iter(body) {
        let whole = c.get(0).expect("match");
        let hash = c[1].to_ascii_lowercase();
        if !seen.insert(hash.clone()) {
            continue;
        }
        let dn = c[3].to_string();
        // magnet целиком, до кавычки: с трекерами после `dn=`.
        let mut magnet = extract_full_magnet(body, whole.start());
        if magnet.is_empty() {
            magnet = whole.as_str().to_string();
        }
        out.push(MagnetVariant {
            hash,
            bytes: parse_int64(&c[2]),
            quality: extract_quality(&dn),
            dn,
            magnet,
        });
    }
    if let Some(original) = out
        .iter()
        .map(|v| original_from_filename(&v.dn))
        .find(|o| !o.is_empty())
    {
        info.original = original;
    }
    (out, info)
}

/// `strconv.ParseInt(s, 10, 64)` для строки цифр: переполнение — MaxInt64.
fn parse_int64(digits: &str) -> i64 {
    digits
        .parse()
        .unwrap_or(if digits.is_empty() { 0 } else { i64::MAX })
}

/// `extractFullMagnet`: от `start` до первой `"` или `<`, разэкранированное.
fn extract_full_magnet(body: &str, start: usize) -> String {
    match body[start..].find(['"', '<']) {
        Some(end) => html_unescape(&body[start..start + end]),
        None => String::new(),
    }
}

/// `extractQuality`: разрешение из имени файла (`O` вместо нуля
/// распознаётся), иначе метка источника.
pub fn extract_quality(dn: &str) -> String {
    let clean = dn.replace('O', "0");
    if let Some(c) = QUALITY_RES.captures(&clean) {
        return format!("{}p", &c[1]);
    }
    for tag in [
        "BDRip", "DVDRip", "HDRip", "WEBRip", "WEB-DL", "CAMRip", "CamRip", "TS",
    ] {
        if dn.contains(tag) {
            return tag.to_string();
        }
    }
    String::new()
}

/// `buildTorrent`: запись одного варианта. Имя и ключ — из названия в
/// списке, качество дописывается к `title` только для показа.
pub fn build_torrent(
    host: &str,
    sec: &Section,
    item: &ListingItem,
    v: &MagnetVariant,
    info: &DetailInfo,
    now: &str,
) -> Option<Torrent> {
    if v.hash.is_empty() || v.magnet.is_empty() {
        return None;
    }
    let (mut name, mut original, mut year) = parse_title(&item.title);
    if year == 0 {
        year = info.year;
    }
    // rufilm — отечественное кино: в имени файла транслитерация русского
    // названия, а не оригинал.
    if original.is_empty() && sec.path != "rufilm" {
        original = info.original.clone();
    }
    let mut title = item.title.trim().to_string();
    if !v.quality.is_empty() && !gostr::to_lower(&title).contains(&gostr::to_lower(&v.quality)) {
        title = format!("{title} [{}]", v.quality);
    }
    if name.trim().is_empty()
        && let Some(c) = TITLE_NAME.captures(&title)
    {
        name = c[1].trim().to_string();
    }
    if name.trim().is_empty() {
        return None;
    }
    let detail_url = if item.detail_url.starts_with("http") {
        item.detail_url.clone()
    } else {
        format!("{host}/{}", item.detail_url.trim_start_matches('/'))
    };
    let short = &v.hash[..v.hash.len().min(8)];
    Some(
        TorrentRecord {
            tracker_name: TRACKER.into(),
            types: sec.types.iter().map(|t| (*t).to_string()).collect(),
            url: format!("{detail_url}#h={short}"),
            title,
            sid: 1,
            pir: 1,
            size_name: human_size(v.bytes),
            magnet: v.magnet.clone(),
            create_time: gotime::format_rfc3339_nano(item.create_time),
            update_time: now.to_string(),
            search_name: search_name(&name),
            search_orig: search_name(first_non_empty(&[&original, &name])),
            name,
            original_name: original,
            relased: year,
            ..TorrentRecord::default()
        }
        .to_map(),
    )
}

/// `parseTitle`: (имя, оригинал, год). У фильма название кончается на
/// «(ГГГГ)», у сериала года нет, и оно обрезается на сезоне или первой `[`.
pub fn parse_title(title: &str) -> (String, String, i64) {
    let (cut, year) = match TITLE_YEAR.captures(title) {
        Some(c) => (
            &title[..c.get(0).expect("match").start()],
            c[1].parse().unwrap_or(0),
        ),
        None => (trim_metadata_blocks(title), 0),
    };
    let cut = cut.trim();
    match cut.find(" / ") {
        Some(idx) => (
            cut[..idx].trim().to_string(),
            cut[idx + 3..].trim().to_string(),
            year,
        ),
        None => (cut.to_string(), String::new(), year),
    }
}

/// `trimMetadataBlocks`: название без года — до блока сезона или первой `[`.
fn trim_metadata_blocks(title: &str) -> &str {
    let mut end = title.len();
    if let Some(m) = TITLE_SEASON.find(title) {
        end = m.start();
    }
    if let Some(i) = title.find('[')
        && i < end
    {
        end = i;
    }
    &title[..end]
}

/// `originalFromFilename`: латинское название из имени `.torrent` — всё до
/// первого года, сезона, разрешения или метки источника, без `US`/`UK` в
/// конце. Ничего латинского — пусто.
pub fn original_from_filename(dn: &str) -> String {
    let base = dn.strip_suffix(".torrent").unwrap_or(dn);
    let tokens: Vec<&str> = base.split('.').collect();
    let Some(end) = tokens.iter().position(|t| is_dn_stop_token(t)) else {
        return String::new();
    };
    if end == 0 {
        return String::new();
    }
    let mut tokens = &tokens[..end];
    if tokens.len() > 1
        && matches!(
            gostr::to_upper(tokens[tokens.len() - 1]).as_str(),
            "US" | "UK"
        )
    {
        tokens = &tokens[..tokens.len() - 1];
    }
    let out = tokens.join(" ").trim().to_string();
    if !out.chars().any(|c| c.is_ascii_alphabetic()) {
        return String::new();
    }
    out
}

/// `isDNStopToken`: год и разрешение — после замены `O` на ноль.
fn is_dn_stop_token(tok: &str) -> bool {
    let norm = tok.replace('O', "0");
    DN_YEAR.is_match(&norm)
        || DN_RES.is_match(&norm)
        || DN_SEASON.is_match(tok)
        || DN_STOP_TOKENS.contains(&gostr::to_lower(tok).as_str())
}

/// `humanSize`: двоичные единицы, два знака после запятой.
pub fn human_size(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    const KB: i64 = 1 << 10;
    const MB: i64 = 1 << 20;
    const GB: i64 = 1 << 30;
    const TB: i64 = 1 << 40;
    let f = bytes as f64;
    if bytes >= TB {
        format!("{:.2} TB", f / TB as f64)
    } else if bytes >= GB {
        format!("{:.2} GB", f / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", f / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", f / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
#[path = "ultradox_tests.rs"]
mod tests;
