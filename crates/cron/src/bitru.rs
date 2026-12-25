//! bitru.org — открытый JSON API сайта (`api.php`), без входа и без браузера.
//!
//! Не порт. В Go два парсера: `bitru` читает страницы сайта, `bitruapi` — API, и они
//! переписывают записи друг друга. Здесь сайт не читается совсем, а `/cron/bitruapi/*`
//! ведёт сюда же.
//!
//! Список — `get=torrents&json={…}`, до 100 раздач от новых к старым; следующая
//! страница — по `before_date`, на последней его нет. `.torrent` —
//! `api.php?download=N`. Описание сайта: не больше 5 запросов в секунду с одного
//! адреса, иначе бан на сутки. Поэтому запросы всех операций идут через одну
//! очередь ([`REQUEST_INTERVAL`]), а 429 пережидается.
//!
//! `added` — время раздачи. Когда её обновляют (вышла новая серия), сайт ставит
//! новое время, и только тогда `.torrent` нужен снова.
//!
//! `parsealltask` проходит весь каталог неделями, от новых к старым: задачи —
//! год и неделя года. Прерванный обход продолжается, пройденный начинается заново
//! не раньше чем через неделю.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ulov_config::TrackerSettings;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{
    Db, Draft, Key, Torrent, as_string, gostr, gourl, merge_torrent, name_to_hash, search_name,
};

use crate::cycle::{self, Task, Tasks, save_json};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::html_unescape;
use crate::torrent::{torrent_to_magnet_public_trackers, without_personal_trackers};
use crate::{CronError, Ctx, ParseResult, ParserLog, RunFlag, Saved};

pub const TRACKER: &str = "bitru";

/// Разделы API, из которых берутся раздачи.
const CATEGORIES: [&str; 3] = ["movie", "serial", "video"];
/// Больше API не отдаёт.
const PAGE_LIMIT: usize = 100;
/// Между началами двух запросов: вдвое реже, чем разрешает сайт, — тем же адресом
/// могут ходить и другие.
const REQUEST_INTERVAL: Duration = Duration::from_millis(500);
/// Ожидания перед повтором запроса, получившего 429.
const RATE_LIMIT_WAITS: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];
/// Не помогли и они — столько не спрашиваем ничего: за превышение сайт банит адрес.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(3600);
/// Столько `.torrent` подряд сайт не отдал — дело не в раздачах, обход
/// останавливается.
const MAX_REFUSED: usize = 20;
/// Сколько страниц читает один обход новых раздач: глубже — дело `parsealltask`.
const MAX_PAGES: usize = 20;
/// Сколько недочитанных кусков помнится.
const MAX_GAPS: usize = 20;
/// Год самой старой раздачи в API (замер 2026-12-25).
const FIRST_YEAR: i16 = 2013;
const WEEK_SECONDS: i64 = 7 * 86_400;
/// Столько недель подряд не прочиталось — обход останавливается.
const MAX_FAILED_WEEKS: usize = 3;

/// Сезон и всё после него. Второй шаблон — только если не подошёл первый:
/// «Карибский сезон 3 сезон» — это «Карибский сезон».
static SEASON: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        re(r"(?i)\s+\d+(?:\s*[-,]\s*\d+)*\s+сезон.*$"),
        re(r"(?i)\s+сезон\s+\d.*$"),
    ]
});
/// «1920x804»; сайт пишет и `х` кириллицей.
static RESOLUTION: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(\d{3,4})\s*[xх×*]\s*(\d{3,4})"));
static YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"\d{4}"));

/// Где в базе лежат раздачи bitru: номер → ключ бакета и адрес записи.
type Known = HashMap<i64, Vec<(Key, String)>>;

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Обходы новых раздач. От `parsealltask` флаг отдельный: первый полный обход
    /// идёт часами, а частоту запросов и так держит общая очередь.
    fresh: AtomicBool,
    full: AtomicBool,
    tasks: Mutex<Tasks>,
    /// Очередь запросов: замок держится весь запрос.
    queue: tokio::sync::Mutex<Queue>,
    /// Живёт, пока идёт полный обход, в том числе между его запусками.
    known: tokio::sync::Mutex<Option<Known>>,
    /// [`FIRST_YEAR`]; тесты обходят каталог короче.
    first_year: i16,
}

#[derive(Default)]
struct Queue {
    /// Начало последнего запроса.
    last: Option<Instant>,
    /// До этого времени запросов нет ([`RATE_LIMIT_PAUSE`]).
    quiet_until: Option<Instant>,
}

/// Недочитанный кусок новых раздач. Обход обрывают отказ сайта и остановка
/// процесса; следующий запуск дочитывает с этого места.
#[derive(Clone, Serialize, Deserialize)]
struct Gap {
    /// `before_date` запроса; 0 — с самых новых.
    before: i64,
    /// `after_date` (`parsefromdate`): такой обход идёт до конца окна, а не до
    /// первой уже записанной раздачи.
    after: Option<i64>,
    /// Сколько страниц ещё можно запросить; неудачные запросы тоже считаются.
    pages: usize,
}

/// Почему обход остановился.
#[derive(Debug)]
enum Stop {
    /// 429 не прошёл и после всех ожиданий.
    RateLimited,
    /// Сайт не отвечает или отвечает не тем.
    Site(CronError),
}

#[derive(Debug)]
struct Item {
    id: i64,
    added: i64,
    record: Torrent,
}

#[derive(Debug, Default)]
struct Page {
    items: Vec<Item>,
    /// `before_date` следующей страницы; `None` — эта последняя.
    before: Option<i64>,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        Parser {
            ctx,
            fresh: AtomicBool::new(false),
            full: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            queue: tokio::sync::Mutex::default(),
            known: tokio::sync::Mutex::new(None),
            first_year: FIRST_YEAR,
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.bitru.clone()
    }

    fn host(&self) -> String {
        let ts = self.settings();
        ts.host.trim().trim_end_matches('/').to_string()
    }

    /// Обходить нечего: статус ответа.
    fn refusal(&self) -> Option<ParseResult> {
        if self.ctx.is_disabled(TRACKER) {
            return Some(ParseResult::with_status("disabled"));
        }
        self.host()
            .is_empty()
            .then(|| ParseResult::with_status("config missing"))
    }

    // ---------------------------------------------------------------- запросы

    /// Тело ответа `api.php?<query>`.
    ///
    /// Браузер не нужен: API отвечает и обычному клиенту. Если Cloudflare всё же
    /// встанет перед ним, челлендж решит `Fetcher`, а страница, отрисованная
    /// браузером, — это HTML, и запрос повторяется уже с его кукой.
    async fn request(&self, query: &str) -> Result<Vec<u8>, Stop> {
        let url = format!("{}/api.php?{query}", self.host());
        let mut ts = self.settings();
        ts.fetch_mode = "standard".into();
        let mut queue = self.queue.lock().await;
        if queue.quiet_until.is_some_and(|t| self.ctx.now() < t) {
            return Err(Stop::RateLimited);
        }
        let mut waits = RATE_LIMIT_WAITS.iter();
        let mut html = false;
        loop {
            if let Some(since) = queue.last.map(|at| self.ctx.now() - at)
                && since < REQUEST_INTERVAL
            {
                self.ctx.fixed_pause(REQUEST_INTERVAL - since).await;
            }
            queue.last = Some(self.ctx.now());
            let res = self
                .ctx
                .fetcher
                .get(&url, &ts)
                .await
                .map_err(|e| Stop::Site(CronError::new(format!("bitru: {e}"))))?;
            if res.status == 429 {
                let Some(wait) = waits.next() else {
                    queue.quiet_until = Some(self.ctx.now() + RATE_LIMIT_PAUSE);
                    tracing::warn!("bitru: still rate limited (429), no requests for an hour");
                    return Err(Stop::RateLimited);
                };
                tracing::info!(
                    "bitru: rate limited (429), waiting {}",
                    ulov_fetch::go_duration(*wait)
                );
                self.ctx.fixed_pause(*wait).await;
                continue;
            }
            let failure = if !(200..300).contains(&res.status) {
                format!("status {}", res.status)
            } else if looks_like_html(&res.body) {
                if !std::mem::replace(&mut html, true) {
                    continue;
                }
                "an HTML page".into()
            } else {
                return Ok(res.body);
            };
            return Err(Stop::Site(CronError::new(format!(
                "bitru: api.php answered {failure}"
            ))));
        }
    }

    /// Страница раздач моложе `after` и старше `before` (0 — с самых новых).
    async fn page(&self, after: Option<i64>, before: i64) -> Result<Page, Stop> {
        let mut params = json!({"category": CATEGORIES, "limit": PAGE_LIMIT});
        if let Some(after) = after {
            params["after_date"] = json!(after.to_string());
        }
        if before != 0 {
            params["before_date"] = json!(before.to_string());
        }
        let query = format!(
            "get=torrents&json={}",
            gourl::query_escape(params.to_string().as_bytes())
        );
        let body = self.request(&query).await?;
        let mut page = parse_page(&self.host(), &body, GoTime::now()).map_err(Stop::Site)?;
        // Граница исключается, а раздач с одним временем бывает несколько: следующая
        // страница начинается на секунду раньше, повторы отсеет обход.
        page.before = page
            .before
            .map(|last| if last + 1 == before { last } else { last + 1 });
        Ok(page)
    }

    /// magnet из `.torrent`. `Ok(None)` — сайт этот файл не отдал.
    async fn download(&self, id: i64) -> Result<Option<String>, Stop> {
        let data = match self.request(&format!("download={id}")).await {
            Ok(data) => data,
            Err(Stop::Site(e)) => {
                tracing::info!("{e} for torrent {id}");
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let magnet = torrent_to_magnet_public_trackers(&data);
        if let Err(e) = &magnet {
            tracing::info!("bitru: torrent {id}: {e}");
        }
        Ok(magnet.ok())
    }

    // ----------------------------------------------------------------- запись

    /// Раздачи страницы — в базу. Вместе со счётчиками — причина остановки и время
    /// раздачи, на которой она случилась: эта раздача и следующие не записаны.
    async fn save(
        &self,
        items: Vec<Item>,
        known: &mut Option<Known>,
    ) -> Result<(Saved, Option<(Stop, i64)>), CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.bitru.log,
        );
        let mut n = Saved::default();
        let mut drafts: BTreeMap<Key, Draft> = BTreeMap::new();
        let mut changed = HashSet::new();
        let mut stop = None;
        let mut refused = Vec::new();
        for item in items {
            let mut incoming = item.record;
            let text = |t: &Torrent, k: &str| as_string(t.get(k)).into_owned();
            let key = name_to_hash(&text(&incoming, "name"), &text(&incoming, "originalname"));
            if key == ":" {
                n.skipped += 1;
                continue;
            }
            let key = Key::from(key);
            let (url, title) = (text(&incoming, "url"), text(&incoming, "title"));
            // Прежние места раздачи: имя вместе с серией, как у Go, другой хост.
            let elsewhere: Vec<(Key, String)> = known
                .iter()
                .flat_map(|k| k.get(&item.id))
                .flatten()
                .filter(|(k, u)| (k, u) != (&key, &url))
                .cloned()
                .collect();
            let mut unreadable = None;
            for k in elsewhere.iter().map(|(k, _)| k).chain([&key]) {
                if !drafts.contains_key(k) {
                    match self.open_draft(k).await {
                        Ok(d) => drop(drafts.insert(k.clone(), d)),
                        Err(e) => unreadable = Some(e),
                    }
                }
            }
            // Один испорченный бакет не должен останавливать весь каталог.
            if let Some(e) = unreadable {
                tracing::warn!("bitru: {url}: {}", e.message);
                plog.failed(&url, &title);
                n.failed += 1;
                continue;
            }
            let existing = elsewhere
                .iter()
                .chain([&(key.clone(), url.clone())])
                .filter_map(|(k, u)| drafts[k].get(u)?.clone())
                .max_by_key(|t| (!text(t, "magnet").trim().is_empty(), created(t)));

            let mut magnet = existing
                .as_ref()
                .filter(|t| !is_outdated(t, item.added, &text(&incoming, "sizeName")))
                .map(|t| without_personal_trackers(text(t, "magnet").trim()))
                .unwrap_or_default();
            if magnet.is_empty() {
                match self.download(item.id).await {
                    Ok(m) => magnet = m.unwrap_or_default(),
                    Err(why) => {
                        stop = Some((why, item.added));
                        break;
                    }
                }
                if magnet.is_empty() {
                    plog.failed(&url, &title);
                    n.failed += 1;
                    refused.push(item.added);
                    if refused.len() == MAX_REFUSED {
                        let e = CronError::new(format!(
                            "bitru: {MAX_REFUSED} .torrent downloads in a row were refused"
                        ));
                        stop = Some((Stop::Site(e), refused[0]));
                        break;
                    }
                    continue;
                }
                refused.clear();
            }
            incoming.insert("magnet".into(), magnet.into());

            let mut moved = false;
            for (k, u) in &elsewhere {
                if drafts.get_mut(k).is_some_and(|d| d.remove(u).is_some()) {
                    changed.insert(k.clone());
                    moved = true;
                }
            }
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            let mut record = r.torrent.expect("a record with a magnet and types");
            // Слияние двигает `createTime` только вперёд, а у записей со страниц
            // сайта там время прогона: оно позже настоящего.
            let retimed = created(&record) != item.added;
            if retimed {
                Arc::make_mut(&mut record)
                    .insert("createTime".into(), incoming["createTime"].clone());
            }
            if let Some(known) = known {
                known.insert(item.id, vec![(key.clone(), url.clone())]);
            }
            drafts
                .get_mut(&key)
                .expect("draft")
                .insert(url.clone(), Some(record));
            if !(r.changed || retimed || moved) {
                n.skipped += 1;
                continue;
            }
            changed.insert(key);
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
            for (key, draft) in drafts {
                if changed.contains(&key) {
                    let when = newest_update(&draft);
                    db.save_draft(&key, draft, when);
                }
            }
        })
        .await
        .map_err(|e| CronError::new(e.to_string()))?;
        Ok((n, stop))
    }

    async fn open_draft(&self, key: &str) -> Result<Draft, CronError> {
        let (db, key) = (self.ctx.db.clone(), key.to_string());
        tokio::task::spawn_blocking(move || db.open_draft(&key))
            .await
            .map_err(|e| CronError::new(e.to_string()))?
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// Раздача уже записана такой, какая она на сайте.
    async fn is_saved(&self, item: Option<&Item>) -> bool {
        let Some(item) = item else { return false };
        let text = |t: &Torrent, k: &str| as_string(t.get(k)).into_owned();
        let r = &item.record;
        let key = name_to_hash(&text(r, "name"), &text(r, "originalname"));
        let Ok(draft) = self.open_draft(&key).await else {
            return false;
        };
        draft
            .get(&text(r, "url"))
            .and_then(Option::as_ref)
            .is_some_and(|t| created(t) == item.added && !text(t, "magnet").trim().is_empty())
    }

    /// Ответ обхода: 429 — статус `rate_limited`, прочее — ошибка.
    fn outcome(
        mut res: ParseResult,
        stop: Option<Stop>,
    ) -> Result<ParseResult, (ParseResult, CronError)> {
        tracing::info!(
            "bitru: done fetched={} added={} updated={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.updated,
            res.skipped,
            res.failed
        );
        match stop {
            None => Ok(res),
            Some(Stop::RateLimited) => {
                res.status = "rate_limited".into();
                Ok(res)
            }
            Some(Stop::Site(e)) => Err((res, e)),
        }
    }

    // ----------------------------------------------------------- новые раздачи

    /// Новые раздачи, до первой уже записанной.
    pub async fn parse(&self) -> Result<ParseResult, (ParseResult, CronError)> {
        self.parse_fresh(None).await
    }

    /// Все раздачи с начала дня `ДД.ММ.ГГГГ` (UTC).
    pub async fn parse_from_date(
        &self,
        date: &str,
    ) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some((y, m, d)) = parse_dd_mm_yyyy(date.trim()) else {
            return Ok(ParseResult::with_status("bad lastnewtor (use dd.MM.yyyy)"));
        };
        self.parse_fresh(Some(unix(gotime::utc_midnight(y, m, d)) - 1))
            .await
    }

    async fn parse_fresh(
        &self,
        after: Option<i64>,
    ) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.fresh) else {
            return Ok(ParseResult::with_status("work"));
        };
        if let Some(r) = self.refusal() {
            return Ok(r);
        }
        let mut res = ParseResult::with_status("ok");
        let mut seen = HashSet::new();
        let mut gaps = self.load_gaps();
        gaps.push(Gap {
            before: 0,
            after,
            // Обход с заданной даты идёт до неё, сколько бы запусков это ни заняло.
            pages: after.map_or(MAX_PAGES, |_| usize::MAX),
        });
        let mut stop = None;
        for _ in 0..MAX_PAGES {
            let Some(gap) = gaps.last_mut() else { break };
            gap.pages = gap.pages.saturating_sub(1);
            let gap = gap.clone();
            // Записано до запроса: обход, который оборвётся посреди страницы,
            // продолжится с неё.
            self.save_gaps(&gaps);
            let page = match self.page(gap.after, gap.before).await {
                Ok(page) => page,
                Err(e) => {
                    stop = Some(e);
                    break;
                }
            };
            let last = page.items.last();
            let done = page.before.is_none() || gap.after.is_none() && self.is_saved(last).await;
            match self
                .save_new(page.items, &mut seen, &mut None, &mut res)
                .await
            {
                Ok(None) => {}
                Ok(Some((why, added))) => {
                    gaps.last_mut().expect("gap").before = added + 1;
                    stop = Some(why);
                    break;
                }
                Err(e) => return Err((res, e)),
            }
            let gap = gaps.last_mut().expect("gap");
            gap.before = page.before.unwrap_or_default();
            if done || gap.pages == 0 {
                gaps.pop();
            }
        }
        self.save_gaps(&gaps);
        Self::outcome(res, stop)
    }

    /// Первые `pages` страниц каталога, даже если раздачи на них уже записаны:
    /// так обновляются сиды и личи.
    pub async fn parse_latest(&self, pages: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.fresh) else {
            return Ok(ParseResult::with_status("work"));
        };
        if let Some(r) = self.refusal() {
            return Ok(r);
        }
        let pages = if pages <= 0 { 5 } else { pages };
        let mut res = ParseResult::with_status("ok");
        let stop = self
            .crawl(None, 0, pages, &mut None, &mut res)
            .await
            .map_err(|e| (res.clone(), e))?;
        Self::outcome(res, stop)
    }

    /// Не больше `pages` страниц окна.
    async fn crawl(
        &self,
        after: Option<i64>,
        before: i64,
        pages: i64,
        known: &mut Option<Known>,
        res: &mut ParseResult,
    ) -> Result<Option<Stop>, CronError> {
        let mut seen = HashSet::new();
        let mut before = before;
        for _ in 0..pages {
            let page = match self.page(after, before).await {
                Ok(page) => page,
                Err(e) => return Ok(Some(e)),
            };
            if let Some((why, _)) = self.save_new(page.items, &mut seen, known, res).await? {
                return Ok(Some(why));
            }
            let Some(next) = page.before else { break };
            before = next;
        }
        Ok(None)
    }

    /// [`Parser::save`] раздач, которых в этом обходе ещё не было.
    async fn save_new(
        &self,
        mut items: Vec<Item>,
        seen: &mut HashSet<i64>,
        known: &mut Option<Known>,
        res: &mut ParseResult,
    ) -> Result<Option<(Stop, i64)>, CronError> {
        items.retain(|i| seen.insert(i.id));
        res.fetched += items.len();
        let (n, stop) = self.save(items, known).await?;
        res.add(n);
        Ok(stop)
    }

    fn gaps_path(&self) -> PathBuf {
        self.ctx.temp_dir().join("bitru_gaps.json")
    }

    fn load_gaps(&self) -> Vec<Gap> {
        std::fs::read(self.gaps_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Недочитанное — в файл; нечего дочитывать — файла нет. Обход, который не
    /// прошёл и первой страницы, не записывается: следующий начнёт с неё же.
    fn save_gaps(&self, gaps: &[Gap]) {
        let mut left: Vec<&Gap> = gaps
            .iter()
            .filter(|g| g.before != 0 && g.pages > 0)
            .collect();
        left.drain(..left.len().saturating_sub(MAX_GAPS));
        let path = self.gaps_path();
        let written = if left.is_empty() {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            save_json(&path, &left)
        };
        if let Err(e) = written {
            tracing::warn!("bitru: cannot save {}: {e}", path.display());
        }
    }

    // ------------------------------------------------------------ весь каталог

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// Задачи полного обхода: недели от [`FIRST_YEAR`] до сегодняшней. Сайт для
    /// этого не нужен.
    pub fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        let mut tasks = self.lock_tasks();
        if add_weeks(&mut tasks, self.first_year, jiff::Timestamp::now()) {
            // Прежние задачи — страницы сайта, их цикл к неделям не относится.
            let _ = std::fs::remove_file(cycle::cycle_path(&self.ctx.data_dir, TRACKER));
        }
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    /// Весь каталог: недели, которых текущий обход ещё не прошёл. `force` — все,
    /// даже пройденные.
    pub async fn parse_all_task(
        &self,
        force: bool,
    ) -> Result<ParseResult, (ParseResult, CronError)> {
        let mut res = ParseResult::with_status("ok");
        let Some(_busy) = RunFlag::try_take(&self.full) else {
            return Ok(ParseResult::with_status("work"));
        };
        if let Some(r) = self.refusal() {
            return Ok(r);
        }
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        if let Err(e) = self.update_tasks_parse() {
            return Err((res, e));
        }
        let due = force || pass_is_due(cycle::load_cycle(&path).as_ref(), GoTime::now());
        let (state, mut weeks) = {
            let mut tasks = self.lock_tasks();
            let (state, _) = cycle::begin_cycle_with(&path, &mut tasks, due, |_| false);
            let weeks: Vec<(String, i64)> = tasks
                .iter()
                .flat_map(|(year, list)| list.iter().map(move |t| (year, t)))
                .filter(|(_, t)| force || cycle::pending_in_cycle(t, Some(&state)))
                .map(|(year, t)| (year.clone(), t.page))
                .collect();
            (state, weeks)
        };
        weeks.sort_by_key(|(year, week)| Reverse((year.clone(), *week)));
        let mut known = self.known.lock().await;
        if weeks.is_empty() {
            *known = None;
            return Ok(res);
        }
        if known.is_none() {
            let db = self.ctx.db.clone();
            *known = tokio::task::spawn_blocking(move || known_records(&db))
                .await
                .ok();
        }

        let total = weeks.len();
        let mut failed_in_a_row = 0;
        let mut stop = None;
        for (i, (year, week)) in weeks.into_iter().enumerate() {
            let (start, end) = week_bounds(&year, week);
            let before = res.clone();
            match self
                .crawl(Some(start - 1), end, i64::MAX, &mut known, &mut res)
                .await
            {
                Ok(None) => {
                    failed_in_a_row = 0;
                    self.settle(&state, &year, week, true);
                    tracing::info!(
                        "bitru: parsealltask {year} week {week} ({}/{total}): fetched={} added={} updated={} skipped={} failed={}",
                        i + 1,
                        res.fetched - before.fetched,
                        res.added - before.added,
                        res.updated - before.updated,
                        res.skipped - before.skipped,
                        res.failed - before.failed
                    );
                }
                Ok(Some(Stop::Site(e))) => {
                    tracing::warn!("bitru: parsealltask {year} week {week}: {}", e.message);
                    self.settle(&state, &year, week, false);
                    failed_in_a_row += 1;
                    if failed_in_a_row == MAX_FAILED_WEEKS {
                        stop = Some(Stop::Site(e));
                        break;
                    }
                }
                Ok(Some(e)) => {
                    stop = Some(e);
                    break;
                }
                Err(e) => return Err((res, e)),
            }
        }
        if stop.is_none() {
            *known = None;
        }
        Self::outcome(res, stop)
    }

    fn settle(&self, state: &cycle::Cycle, year: &str, week: i64, ok: bool) {
        let mut tasks = self.lock_tasks();
        for task in tasks.get_mut(year).into_iter().flatten() {
            if task.page == week && cycle::note_attempt(TRACKER, task, Some(state), ok) && ok {
                task.update_time = gotime::format_rfc3339_nano(GoTime::now());
            }
        }
        if let Err(e) = self.save_tasks(&tasks) {
            tracing::warn!("bitru: cannot save the tasks: {}", e.message);
        }
    }
}

// ------------------------------------------------------------------- задачи

/// Дополняет задачи неделями от `first_year` до `now`; прочие задачи убирает. `true` — убирать
/// было что.
fn add_weeks(tasks: &mut Tasks, first_year: i16, now: jiff::Timestamp) -> bool {
    let today = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    let is_year = |k: &str| {
        k.parse()
            .is_ok_and(|y: i16| (first_year..=today.year()).contains(&y))
    };
    let before = tasks.len();
    tasks.retain(|k, _| is_year(k));
    let foreign = tasks.len() != before;
    for year in first_year..=today.year() {
        let last = if year == today.year() {
            i64::from(today.day_of_year() - 1) / 7
        } else {
            52
        };
        let list = tasks.entry(year.to_string()).or_default();
        for week in 0..=last {
            if !list.iter().any(|t| t.page == week) {
                list.push(Task::new(week));
            }
        }
        list.sort_by_key(|t| t.page);
    }
    foreign
}

/// Неделя года в секундах Unix, конец не входит. Неделя 0 начинается 1 января,
/// последняя кончается вместе с годом.
fn week_bounds(year: &str, week: i64) -> (i64, i64) {
    let year: i64 = year.parse().unwrap_or(i64::from(FIRST_YEAR));
    let start = |y| unix(gotime::utc_midnight(y, 1, 1));
    let from = start(year) + week * WEEK_SECONDS;
    (from, (from + WEEK_SECONDS).min(start(year + 1)))
}

/// Пора начинать каталог заново: прошлый обход начат неделю назад или раньше.
fn pass_is_due(last: Option<&cycle::Cycle>, now: GoTime) -> bool {
    last.and_then(|c| gotime::parse_rfc3339_strict(&c.started_at))
        .is_none_or(|t| unix(now) - unix(t) >= WEEK_SECONDS)
}

/// Все записи bitru в базе.
fn known_records(db: &Db) -> Known {
    let mut known = Known::new();
    for key in db.sorted_master_keys() {
        let Ok(bucket) = db.open_read_no_cache(&key) else {
            continue;
        };
        for (url, t) in &bucket {
            let Some(t) = t else { continue };
            if as_string(t.get("trackerName")) == TRACKER
                && let Some(id) = record_id(url)
            {
                known
                    .entry(id)
                    .or_default()
                    .push((key.clone(), url.clone()));
            }
        }
    }
    known
}

fn record_id(url: &str) -> Option<i64> {
    url.rsplit_once("details.php?id=")?.1.parse().ok()
}

// ------------------------------------------------------------------- запись

fn unix(t: GoTime) -> i64 {
    t.unix_nanos().div_euclid(1_000_000_000) as i64
}

fn created_time(t: &Torrent) -> Option<GoTime> {
    gotime::parse_rfc3339_strict(as_string(t.get("createTime")).trim())
}

/// `createTime` записи; 0 — нет или с долями секунды (время прогона, а не раздачи).
fn created(t: &Torrent) -> i64 {
    created_time(t)
        .filter(|t| t.unix_nanos() % 1_000_000_000 == 0)
        .map_or(0, unix)
}

/// Нужен новый `.torrent`: раздачу обновили после того, как её записали.
///
/// У записей, снятых со страниц сайта, в `createTime` — время прогона или время без
/// секунд; у них о файле говорит размер.
fn is_outdated(old: &Torrent, added: i64, size_name: &str) -> bool {
    let at = created(old);
    if at == added {
        return false;
    }
    at % 60 != 0 || as_string(old.get("sizeName")).trim() != size_name
}

/// Время бакета — самое позднее `updateTime` его записей: сиды его не двигают.
fn newest_update(bucket: &Draft) -> GoTime {
    bucket
        .values()
        .flatten()
        .filter_map(|t| {
            ["updateTime", "createTime"]
                .iter()
                .find_map(|k| gotime::parse_rfc3339_strict(as_string(t.get(*k)).trim()))
        })
        .max_by_key(|t| t.unix_nanos())
        .unwrap_or_else(GoTime::now)
}

// ------------------------------------------------------------------- разбор

/// Ответ `get=torrents`. Числа API отдаёт то числом, то строкой.
fn parse_page(host: &str, body: &[u8], now: GoTime) -> Result<Page, CronError> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| CronError::new(format!("bitru: bad JSON from api.php: {e}")))?;
    let error = &v["error"];
    if !error.is_null() {
        return Err(CronError::new(format!("bitru: api.php: {}", text(error))));
    }
    let Some(items) = v["result"]["items"].as_array() else {
        return Err(CronError::new("bitru: api.php answered without a list"));
    };
    Ok(Page {
        items: items
            .iter()
            .filter_map(|w| parse_item(host, &w["item"], now))
            .collect(),
        before: Some(int(&v["result"]["before_date"])).filter(|b| *b > 0),
    })
}

/// Раздача. Из чужого раздела, без номера, времени или имени — `None`.
fn parse_item(host: &str, item: &Value, now: GoTime) -> Option<Item> {
    let (torrent, info, template) = (&item["torrent"], &item["info"], &item["template"]);
    let (id, added) = (int(&torrent["id"]), int(&torrent["added"]));
    let category = gostr::to_lower(&text(&template["category"]));
    let types = record_types(&category, &template["subsection"]);
    if types.is_empty() || id <= 0 || added <= 0 {
        return None;
    }
    let (full_name, full_original) = (text(&info["name"]), text(&template["orig_name"]));
    let (name, original) = names(&full_name, &full_original, category != "movie");
    if name.is_empty() {
        return None;
    }
    let year = text(&info["year"]);
    let size = int(&torrent["size"]);
    let record = TorrentRecord {
        tracker_name: TRACKER.into(),
        types: types.iter().map(|t| t.to_string()).collect(),
        url: format!("{host}/details.php?id={id}"),
        title: title(&full_name, &full_original, &year, template),
        sid: int(&torrent["seeders"]),
        pir: int(&torrent["leechers"]),
        size,
        size_name: format_size(size),
        create_time: gotime::format_rfc3339_nano(GoTime::from_unix(added, 0)),
        update_time: gotime::format_rfc3339_nano(now),
        search_name: search_name(&name),
        search_orig: search_name(&original),
        name,
        original_name: original,
        relased: YEAR
            .find(&year)
            .and_then(|y| y.as_str().parse().ok())
            .unwrap_or(0),
        ..TorrentRecord::default()
    };
    Some(Item {
        id,
        added,
        record: record.to_map(),
    })
}

/// Строка или число как текст: сущности разобраны, пробелы схлопнуты.
fn text(v: &Value) -> String {
    let s = as_string(Some(v));
    html_unescape(&s)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Типы записи; пусто — раздача не берётся. Аниме и мультфильмы на сайте —
/// подразделы фильмов и сериалов, а документальное кино, передачи и спорт —
/// подразделы раздела `video`.
fn record_types(category: &str, subsection: &Value) -> &'static [&'static str] {
    let has = |names: &[&str]| {
        subsection
            .as_array()
            .is_some_and(|l| l.iter().any(|v| names.contains(&&*text(v))))
    };
    match category {
        "movie" | "serial" if has(&["Аниме"]) => &["anime"],
        "movie" if has(&["Мультфильм"]) => &["multfilm"],
        "movie" => &["movie"],
        "serial" if has(&["Мультфильм"]) => &["multserial"],
        "serial" => &["serial"],
        // Типов для них нет, а трейлер сошёл бы за сам фильм.
        "video" if has(&["Клипы", "Трейлер", "Уроки"]) => &[],
        "video" => {
            let documentary = has(&["Документальный", "Исторический", "Научный", "Биография"]);
            match (has(&["Шоу"]), documentary) {
                (true, true) => &["docuserial", "tvshow"],
                (true, false) => &["tvshow"],
                // Фильм это или сериал, сайт не говорит.
                (false, true) => &["docuserial", "documovie"],
                _ if has(&["Спорт"]) => &["sport"],
                // И «Квартирник у Маргулиса», и фильм-концерт.
                _ if has(&["Концерт"]) => &["documovie", "tvshow"],
                _ if has(&["Детское"]) => &["tvshow"],
                _ => &[],
            }
        }
        _ => &[],
    }
}

/// Имя и оригинал для ключа: первое и последнее из всех названий раздачи (одно —
/// оно же и оригинал), без сезона и серий («Страна пожаров 4 сезон (1-15 из 20)»). С ними каждая новая
/// серия уходила бы в новый бакет, а прежняя запись оставалась.
fn names(name: &str, original: &str, serial: bool) -> (String, String) {
    let clean = |part: &str| {
        let mut s = part.split(['(', '[', '|']).next().unwrap_or("").trim();
        if serial && let Some(m) = SEASON.iter().find_map(|r| r.find(s)) {
            s = &s[..m.start()];
        }
        if s.is_empty() { part } else { s }.to_string()
    };
    let parts: Vec<&str> = name
        .split(" / ")
        .chain(original.split(" / "))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    match parts.as_slice() {
        [] => Default::default(),
        [one] => (clean(one), clean(one)),
        [first, .., last] => (clean(first), clean(last)),
    }
}

/// Название, как его составляет сайт: «Имя / Оригинал (год) BDRip 1080p | HEVC |
/// прочее @ озвучка». По нему узнаются качество и студия озвучки.
fn title(name: &str, original: &str, year: &str, template: &Value) -> String {
    let video = &template["video"];
    let mut out = name.to_string();
    if !original.is_empty() {
        let separator = if name.is_empty() { "" } else { " / " };
        out += &format!("{separator}{original}");
    }
    if !year.is_empty() {
        out += &format!(" ({year})");
    }
    for (separator, part) in [
        (" ", text(&video["quality"])),
        (" ", resolution(&text(&video["resolution"])).to_string()),
        (" | ", codec(&text(&video["codec"])).to_string()),
        (" | ", text(&template["other"])),
        (" @ ", text(&template["translation_author"])),
    ] {
        if !part.is_empty() {
            out += &format!("{separator}{part}");
        }
    }
    out
}

/// «1920x804» — 1080p; меньше 720p сайт не подписывает.
fn resolution(v: &str) -> &'static str {
    let Some(c) = RESOLUTION.captures(v) else {
        return "";
    };
    let side = |i: usize| c[i].parse::<u32>().unwrap_or(0);
    match (side(1), side(2)) {
        (w, h) if w >= 3000 || h >= 2000 => "2160p",
        (w, h) if w >= 1800 || h >= 1000 => "1080p",
        (w, h) if w >= 1200 || h >= 720 => "720p",
        _ => "",
    }
}

/// «H.265 (HEVC)» — HEVC; старые кодеки сайт не подписывает.
fn codec(v: &str) -> &'static str {
    ["AVC", "HEVC", "AV1"]
        .into_iter()
        .find(|c| v.contains(c))
        .unwrap_or("")
}

/// Размер, как его пишет сайт.
fn format_size(bytes: i64) -> String {
    let b = bytes as f64;
    const K: f64 = 1024.0;
    for (unit, name) in [(K, "КБ"), (K * K, "МБ"), (K * K * K, "ГБ")] {
        if b < 1000.0 * unit {
            return format!("{:.2} {name}", b / unit);
        }
    }
    format!("{:.2} ТБ", b / (K * K * K * K))
}

/// `ДД.ММ.ГГГГ`.
fn parse_dd_mm_yyyy(s: &str) -> Option<(i64, i64, i64)> {
    let b = s.as_bytes();
    let shape = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            2 | 5 => *c == b'.',
            _ => c.is_ascii_digit(),
        });
    if !shape {
        return None;
    }
    let (d, m, y) = (
        s[..2].parse().ok()?,
        s[3..5].parse().ok()?,
        s[6..].parse().ok()?,
    );
    ((1..=12).contains(&m) && (1..=gotime::month_days(y, m)).contains(&d)).then_some((y, m, d))
}

/// Первый непробельный байт — `<`.
fn looks_like_html(data: &[u8]) -> bool {
    data.iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| *b == b'<')
}

/// `CleanTitleForSearch`: имя без года в скобках и всего после него, без
/// `SxxEyy`, «N сезон», качества, источника, кодеков, скобок и группы релиза.
/// Ничего не осталось — исходная строка. Порт Go, парсеру не нужна: её берёт только
/// `/dev/fixbitrunames`.
pub fn clean_title_for_search(title: &str) -> String {
    static YEAR_BRACKET: LazyLock<Regex> = LazyLock::new(|| re(r"[(\[]\d{4}[)\]]"));
    static SXXEXX: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?i)\b(S\d{1,2}E\d{1,2}|S\d{1,2}E?\d{0,2}|E\d{1,2}|\d{1,2}x\d{1,2})\b")
    });
    static SEASON_WORD: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)\s*\d{1,2}(-\d{1,2})?\s*сезон\s*.*$"));
    static SEASON_WORD2: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)\b(Сезон|Season)\s*\d{1,2}\b.*$"));
    static QUALITY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(2160p|1080p|720p|480p)\b"));
    static SOURCE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?i)\b(WEB[-\s]?DL|WEB[-\s]?Rip|BDRip|BDRemux|HDRip|BluRay|BRRip|DVDRip|HDTV)\b")
    });
    static CODEC: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)\b(x264|x265|h\.?264|h\.?265|hevc|avc|aac|ac3|dts)\b"));
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| re(r"[\[\]|]"));
    static MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"\s{2,}"));
    static RELEASE_GROUP: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)[.\s]+-\s*[A-Za-z0-9][A-Za-z0-9.-]*$"));
    let trim_right = |s: &str, cutset: &str| s.trim_end_matches(|c| cutset.contains(c)).to_owned();

    if title.trim().is_empty() {
        return title.to_owned();
    }
    let mut t = title.trim().to_owned();
    if let Some(m) = YEAR_BRACKET.find(&t)
        && m.start() > 0
    {
        t.truncate(m.start());
    }
    for (r, with) in [
        (&SXXEXX, ""),
        (&SEASON_WORD, ""),
        (&SEASON_WORD2, ""),
        (&QUALITY, ""),
        (&SOURCE, ""),
        (&CODEC, ""),
        (&BRACKETS, " "),
        (&MULTI_SPACE, " "),
    ] {
        t = r.replace_all(&t, with).into_owned();
    }
    t = trim_right(t.trim(), " /|-");
    t = RELEASE_GROUP.replace_all(&t, "").into_owned();
    t = trim_right(t.trim(), " -");
    if t.trim().is_empty() {
        return title.to_owned();
    }
    t
}

#[cfg(test)]
#[path = "bitru_tests.rs"]
mod tests;
