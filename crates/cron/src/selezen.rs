//! selezen — релизы студии озвучки на DLE, порт `cron/selezen` из jacred-go.
//!
//! - **Вход обязателен, а каталог открыт гостям.** Гостевой
//!   `/relizy-ot-selezen/` — полный список карточек с `dle_root`; участника
//!   отличает только имя учётной записи в шапке (`>логин<`,
//!   [`Parser::logged_out`]). Поэтому сессия проверяется до обхода
//!   ([`Parser::authorize`]): иначе мёртвая кука дала бы чистый ноль.
//! - magnet — со страницы раздачи. Она качается у каждой строки, у которой
//!   magnet не нашёлся в базе: и у известной раздачи с тем же адресом
//!   (Go ищет magnet только у записи с тем же номером под другим адресом).
//! - Гостевая страница посреди обхода — сброс куки, вход и ещё попытка;
//!   снова гостевая — отказ авторизации. Кука из конфига не сбрасывается.
//! - Пауза входа — 2 минуты после попытки; сброс сессии её снимает.
//! - Задачи — плоский список страниц (`[{"updateTime","page"}]`), а не
//!   карта разделов. Обрезка задач за пейджером — только если корень
//!   оказался каталогом (`dle_root`).
//!
//! Отличие от Go: форма входа уходит через общий [`ulov_fetch::Fetcher`]
//! (отпечаток Chrome, прокси трекера), а не отдельным `http.Client` с
//! отпечатком Go.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, cookie_names, domain_from_host};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, gostr, gourl, merge_torrent, name_to_hash, search_name};

use crate::cycle::{self, Cycle, Task};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::save::{ParserLog, Saved};
use crate::text::{first_non_empty, html_unescape};
use crate::{CronError, Ctx, ParseResult, RunFlag, STATUS_WORK_LOGIN};

pub const TRACKER: &str = "selezen";

const LOGIN_COOLDOWN: Duration = Duration::from_secs(120);

/// `selezenUA`: им идут и каталог, и страницы раздач, и вход.
pub const SELEZEN_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const LOGIN_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

/// Признак каталога DLE: без него тело — не список, даже с ответом 200.
pub const CATALOG_MARKER: &str = "dle_root";

/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

static ROW_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"card overflow-hidden"));
static CARD_URL_TITLE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<a href="(https?://[^"]+)"><h4 class="card-title">([^<]+)</h4>"#));
static CREATE_TIME: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"class="bx bx-calendar"></span>\s*([0-9]{2}\.[0-9]{2}\.[0-9]{4} [0-9]{2}:[0-9]{2})</a>"#)
});
static SID: LazyLock<Regex> = LazyLock::new(|| re(r#"<i class="bx bx-chevrons-up"></i>([0-9 ]+)"#));
static PIR: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<i class="bx bx-chevrons-down"></i>([0-9 ]+)"#));
static SIZE_NAME: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<span class="bx bx-download"></span>([^<]+)</a>"#));
static MAGNET: LazyLock<Regex> = LazyLock::new(|| re(r#"href="(magnet:\?xt=urn:btih:[^"]+)""#));
static ITEM_ID: LazyLock<Regex> = LazyLock::new(|| re(r"/relizy-ot-selezen/(\d+)-"));
static MOVIE_MAIN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / [^/]+ / ([^/\(]+) \(([0-9]{4})\)"));
static MOVIE_SHORT: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / ([^/\(]+) \(([0-9]{4})\)"));
static SERIAL_SEASON: LazyLock<Regex> = LazyLock::new(|| re(r"\[S\d+\]"));
static SERIAL_EPISODE: LazyLock<Regex> = LazyLock::new(|| re(r"\[\d+[xх]\d+"));
static CLEAN_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[\t\r\n\x{00A0} ]+"));
static BAD_ANIME_MARKER: LazyLock<Regex> = LazyLock::new(|| re(r">Аниме</a>"));
static MULT_MARKER: LazyLock<Regex> = LazyLock::new(|| re(r">Мульт|>мульт"));
static LOGIN_SESSION_COOKIE: LazyLock<Regex> = LazyLock::new(|| re(r"PHPSESSID=([^;]+)(;|$)"));
static PAGE_LINKS: LazyLock<Regex> = LazyLock::new(|| re(r"/relizy-ot-selezen/page/([0-9]+)/"));
static FALLBACK_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|/|\(|\|)"));

#[derive(Default)]
struct Session {
    cookie: String,
    /// `lastLoginAttempt`: от неё считается пауза входа.
    last_attempt: Option<Instant>,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`, как в Go.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Vec<Task>>,
    session: Mutex<Session>,
    /// Домен сохранённой сессии — от хоста при запуске, как в Go.
    domain: String,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let tasks = cycle::load_task_list(&tasks_path(&ctx)).unwrap_or_default();
        let domain = domain_from_host(&ctx.config().trackers.selezen.host);
        let (saved, _) = ctx.fetcher.sessions().load_auth(&domain);
        if !saved.is_empty() {
            tracing::info!("selezen: loaded saved cookie from disk");
        }
        Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            session: Mutex::new(Session {
                cookie: saved,
                last_attempt: None,
            }),
            domain,
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.selezen.clone()
    }

    /// Хост без пробелов и `/` в конце.
    fn host(&self) -> String {
        self.settings()
            .host
            .trim()
            .trim_end_matches('/')
            .to_string()
    }

    fn lock_session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Vec<Task>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn delay(&self) {
        self.ctx.delay(self.settings().parse_delay).await;
    }

    /// `Parse`: страницы `parse_from`..`parse_to` (0 — не задано; без обоих —
    /// первая), в любом порядке концов.
    pub async fn parse(
        &self,
        parse_from: i64,
        parse_to: i64,
    ) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        if self.host().is_empty() {
            return Ok(ParseResult::with_status("conf"));
        }
        let (mut start, mut end) = (1, 1);
        if parse_from > 0 {
            start = parse_from;
            end = parse_from;
        }
        if parse_to > 0 {
            end = parse_to;
        }
        if start > end {
            std::mem::swap(&mut start, &mut end);
        }
        // Сессия — до обхода: каталог открыт гостям, и мёртвая кука иначе
        // дала бы чистый ноль.
        if let Err(e) = self.authorize().await {
            tracing::info!("{}", e.message);
            return Err((ParseResult::with_status(STATUS_WORK_LOGIN), e));
        }
        let mut res = ParseResult::with_status("ok");
        for page in start..=end {
            if page > start {
                self.delay().await;
            }
            match self.parse_page(page).await {
                Ok((parsed, saved)) => {
                    res.fetched += parsed;
                    res.add(saved);
                }
                Err(e) => return Err((res, e)),
            }
        }
        tracing::info!(
            "selezen: done parsed={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `parsePage`: строк на странице и итог записи.
    async fn parse_page(&self, page: i64) -> Result<(usize, Saved), CronError> {
        let host = self.host();
        let url = if page > 1 {
            format!("{host}/relizy-ot-selezen/page/{page}/")
        } else {
            format!("{host}/relizy-ot-selezen/")
        };
        let (cookie, body) = self.fetch_listing(&url, page).await?;
        if body.is_empty() {
            return Ok((0, Saved::default()));
        }
        let torrents = parse_page_html(&body, GoTime::now());
        if torrents.is_empty() {
            return Ok((0, Saved::default()));
        }
        let n = torrents.len();
        let saved = self.save(&cookie, torrents).await?;
        Ok((n, saved))
    }

    /// `invalidateCookie`: забывает сессию в памяти и на диске и снимает
    /// паузу входа.
    pub(crate) fn invalidate_cookie(&self) {
        *self.lock_session() = Session::default();
        self.ctx.fetcher.sessions().delete_auth(&self.domain);
    }

    /// `loginConfigured`: кука или пара логин и пароль.
    fn login_configured(&self) -> bool {
        let ts = self.settings();
        !ts.cookie.trim().is_empty()
            || (!ts.login.u.trim().is_empty() && !ts.login.p.trim().is_empty())
    }

    /// `authorize`: сессия до обхода. Сама кука здесь не проверяется — её
    /// проверяет первая же страница.
    pub(crate) async fn authorize(&self) -> Result<(), CronError> {
        if !self.login_configured() {
            return Err(err_no_credentials());
        }
        let cookie = self.ensure_cookie().await?;
        if cookie.trim().is_empty() {
            return Err(CronError::new("selezen: login produced no session cookie"));
        }
        Ok(())
    }

    /// `loggedOut`: на странице нет `>логин<`. Без логина в конфиге (только
    /// кука) — никогда.
    pub(crate) fn logged_out(&self, body: &str) -> bool {
        let user = self.settings().login.u.trim().to_string();
        if user.is_empty() {
            return false;
        }
        !body.contains(&format!(">{user}<"))
    }

    /// `fetchListing`: страница каталога с сессией. Гостевая — сброс куки,
    /// вход и ещё одна попытка; снова гостевая — отказ авторизации.
    pub(crate) async fn fetch_listing(
        &self,
        url: &str,
        page: i64,
    ) -> Result<(String, String), CronError> {
        for attempt in 0..2 {
            let cookie = self.ensure_cookie().await?;
            if cookie.trim().is_empty() {
                return Err(CronError::new(format!(
                    "selezen: page {page} has no session cookie"
                )));
            }
            let (body, len) = self.fetch_text(url, &cookie).await?;
            if body.is_empty() || !body.contains(CATALOG_MARKER) {
                // Не пустая страница: её бы засчитали пройденной.
                return Err(CronError::new(format!(
                    "selezen: page {page} returned {len} bytes that are not a catalog page ({url})"
                )));
            }
            if !self.logged_out(&body) {
                return Ok((cookie, body));
            }
            if attempt == 0 && self.settings().cookie.trim().is_empty() {
                tracing::info!(
                    "selezen: page {page} missing the user marker — cookie expired, re-logging in"
                );
                self.invalidate_cookie();
                continue;
            }
            break;
        }
        Err(CronError::not_authorized(format!(
            "selezen: page {page} is still missing the account marker after a fresh login"
        )))
    }

    /// `ensureCookie`: кука из конфига, иначе живая, иначе вход — не чаще
    /// раза в 2 минуты.
    pub(crate) async fn ensure_cookie(&self) -> Result<String, CronError> {
        let configured = self.settings().cookie.trim().to_string();
        if !configured.is_empty() {
            return Ok(configured);
        }
        {
            let mut s = self.lock_session();
            if !s.cookie.trim().is_empty() {
                return Ok(s.cookie.clone());
            }
            if let Some(at) = s.last_attempt {
                let since = at.elapsed();
                if since < LOGIN_COOLDOWN {
                    return Err(CronError::new(format!(
                        "selezen: login cooldown, retry in {}",
                        crate::godate::round_seconds(LOGIN_COOLDOWN - since)
                    )));
                }
            }
            s.last_attempt = Some(Instant::now());
        }
        let cookie = self.take_login().await?;
        self.lock_session().cookie.clone_from(&cookie);
        if !cookie.is_empty() {
            self.ctx.fetcher.sessions().save_auth(&self.domain, &cookie);
        }
        Ok(cookie)
    }

    /// `takeLogin`: форма DLE на корень сайта без редиректа; сессия —
    /// первый непустой `PHPSESSID` из `Set-Cookie`.
    pub(crate) async fn take_login(&self) -> Result<String, CronError> {
        let mut ts = self.settings();
        let host = self.host();
        if host.is_empty() {
            return Err(CronError::new("selezen: host is not configured"));
        }
        if ts.login.u.trim().is_empty() || ts.login.p.trim().is_empty() {
            return Err(err_no_credentials());
        }
        // url.Values.Encode: ключи по алфавиту.
        let form = format!(
            "login=submit&login_name={}&login_not_save=1&login_password={}",
            gourl::query_escape(ts.login.u.as_bytes()),
            gourl::query_escape(ts.login.p.as_bytes())
        );
        ts.cookie.clear();
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            user_agent: SELEZEN_UA.into(),
            extra_headers: vec![
                ("Accept".into(), LOGIN_ACCEPT.into()),
                ("Accept-Language".into(), "en-US,en;q=0.9".into()),
                ("Referer".into(), format!("{host}/")),
                ("Origin".into(), host.clone()),
            ],
            no_redirect: true,
            ..FetchOptions::default()
        };
        let res = self
            .ctx
            .fetcher
            .request(&host, &ts, opts)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        let set = res.set_cookies();
        for line in &set {
            if let Some(m) = LOGIN_SESSION_COOKIE.captures(line) {
                let sess = m[1].trim();
                if !sess.is_empty() {
                    tracing::info!("selezen: login OK, cookies: [PHPSESSID _ym_isad]");
                    return Ok(format!("PHPSESSID={sess}; _ym_isad=2;"));
                }
            }
        }
        // Неверный пароль, переименованная кука и страница ошибки.
        Err(CronError::new(format!(
            "selezen: login POST returned {} without a session cookie; set: [{}]",
            res.status,
            cookie_names(&set)
        )))
    }

    /// `fetchText`: GET через общий клиент (режим трекера и Cloudflare) —
    /// тело и его длина в байтах. Ответ не 2xx — пустое тело.
    async fn fetch_text(&self, url: &str, cookie: &str) -> Result<(String, usize), CronError> {
        let ts = self.settings();
        let res = self
            .ctx
            .fetcher
            .get_ext(url, &ts, cookie, SELEZEN_UA)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Ok((String::new(), 0));
        }
        Ok((res.text(), res.body.len()))
    }

    /// `fetchMagnet`: magnet со страницы раздачи; нет страницы — пусто.
    async fn fetch_magnet(&self, cookie: &str, url: &str) -> Result<String, CronError> {
        let (body, _) = self.fetch_text(url, cookie).await?;
        if body.is_empty() {
            return Ok(String::new());
        }
        Ok(html_unescape(&match_decode(&MAGNET, &body)))
    }

    /// `saveTorrents`: строки страницы в базу. Запись того же номера под
    /// другим адресом отдаёт свой magnet; иначе он качается со страницы
    /// раздачи.
    async fn save(&self, cookie: &str, torrents: Vec<Torrent>) -> Result<Saved, CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.selezen.log,
        );
        let mut n = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        for mut incoming in torrents {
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
                let loaded = tokio::task::spawn_blocking(move || db.open_draft(&k))
                    .await
                    .map_err(|e| CronError::new(e.to_string()))?
                    .map_err(|e| CronError::new(e.to_string()))?;
                buckets.insert(key.clone(), loaded);
            }
            let url = as_string(incoming.get("url"));
            if url.trim().is_empty() {
                n.skipped += 1;
                continue;
            }
            // Где лежит прежняя запись: под тем же адресом или под другим с
            // тем же номером.
            let bucket = &buckets[&key];
            let mut found: Option<(String, Option<Arc<Torrent>>)> =
                bucket.get(&url).map(|t| (url.clone(), t.clone()));
            if found.is_none() {
                let id = item_id(&url);
                if !id.is_empty()
                    && let Some((old_url, old)) = bucket.iter().find(|(u, _)| item_id(u) == id)
                {
                    let magnet = old.as_ref().map(|t| as_string(t.get("magnet")));
                    if let Some(m) = magnet.filter(|m| !m.trim().is_empty()) {
                        incoming.insert("magnet".into(), m.into());
                    }
                    found = Some((old_url.clone(), old.clone()));
                }
            }
            if as_string(incoming.get("magnet")).trim().is_empty() {
                let magnet = match self.fetch_magnet(cookie, &url).await {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::info!("selezen: magnet {url} failed: {}", e.message);
                        n.failed += 1;
                        continue;
                    }
                };
                if magnet.trim().is_empty() {
                    n.failed += 1;
                    continue;
                }
                incoming.insert("magnet".into(), magnet.into());
            }
            let (place, existing) = found.unwrap_or_else(|| (url.clone(), None));
            let had_record = existing.is_some();
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            let bucket = buckets.get_mut(&key).expect("bucket");
            // Как в Go: прежняя запись меняется на месте, и при переносе
            // по номеру старый и новый адрес держат одну и ту же карту.
            if had_record && let Some(t) = &r.torrent {
                bucket.insert(place, Some(t.clone()));
            }
            if !r.changed {
                n.skipped += 1;
                continue;
            }
            changed.insert(key, file_time(r.torrent.as_deref()));
            let title = as_string(incoming.get("title"));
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
        tokio::task::spawn_blocking(move || {
            for (key, when) in changed {
                if let Some(b) = buckets.remove(&key) {
                    db.save_draft(&key, b, when);
                }
            }
        })
        .await
        .map_err(|e| CronError::new(e.to_string()))?;
        Ok(n)
    }

    fn save_tasks(&self, tasks: &[Task]) -> Result<(), CronError> {
        cycle::save_task_list(&tasks_path(&self.ctx), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `UpdateTasksParse`: страницы 1..последняя по пейджеру корня каталога.
    pub async fn update_tasks_parse(&self) -> Result<Option<Vec<Task>>, CronError> {
        let cookie = self.ensure_cookie().await?;
        let host = self.host();
        if host.is_empty() {
            return Ok(None);
        }
        let (body, _) = self
            .fetch_text(&format!("{host}/relizy-ot-selezen/"), &cookie)
            .await?;
        let max_page = max_page(&body);
        // Улика, что пейджер прочитан с каталога, — отдельно от него самого:
        // пейджер начинается с 1, и непрочитанный неотличим от каталога в
        // одну страницу.
        let is_listing = body.contains(CATALOG_MARKER);

        let mut tasks = self.lock_tasks();
        let mut pages: BTreeMap<i64, Task> = tasks.iter().map(|t| (t.page, t.clone())).collect();
        for page in 1..=max_page {
            pages.entry(page).or_insert_with(|| Task {
                update_time: NEVER.into(),
                ..Task::new(page)
            });
        }
        let mut merged: Vec<Task> = pages.into_values().collect();
        let pruned = if is_listing {
            cycle::prune_task_pages(&mut merged, max_page)
        } else {
            0
        };
        if pruned > 0 {
            tracing::info!(
                "selezen: updatetasksparse maxPage={max_page} pruned={pruned} remaining={}",
                merged.len()
            );
        }
        *tasks = merged;
        self.save_tasks(&tasks)?;
        Ok(Some(tasks.clone()))
    }

    /// Итог страницы в цикле. Неудача тратит её бюджет; успех ещё ставит
    /// сегодняшнюю полночь в местной зоне.
    fn settle(&self, cycle_state: &Cycle, page: i64, ok: bool) {
        let zone = self.ctx.local_zone();
        let mut tasks = self.lock_tasks();
        if let Some(task) = tasks.iter_mut().find(|t| t.page == page)
            && cycle::note_attempt(TRACKER, task, Some(cycle_state), ok)
            && ok
        {
            task.mark_today_in(&zone);
        }
        let _ = self.save_tasks(&tasks);
    }

    /// `ParseAllTask`: все страницы текущего цикла. Без задач сначала
    /// `updatetasksparse`. Сессия до обхода не проверяется: её спросит первая
    /// страница, и отказ авторизации останавливает обход.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        if self.lock_tasks().is_empty() {
            tracing::info!("selezen: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let zone = self.ctx.local_zone();
        let (cycle_state, pending_at_start, total, snapshot) = {
            let mut tasks = self.lock_tasks();
            let (state, pending) = cycle::begin_cycle_list(&path, &mut tasks, true, |task| {
                cycle::updated_today_go(task, &zone)
            });
            if pending != tasks.len() {
                let _ = self.save_tasks(&tasks);
            }
            (state, pending, tasks.len(), tasks.clone())
        };

        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for task in &snapshot {
            if !force && !cycle::pending_in_cycle(task, Some(&cycle_state)) {
                continue;
            }
            self.delay().await;
            let (parsed, saved) = match self.parse_page(task.page).await {
                Ok(r) => r,
                Err(e) if e.not_authorized => {
                    tracing::info!(
                        "selezen: parsealltask stopped at page={}: {}",
                        task.page,
                        e.message
                    );
                    return Err(e);
                }
                Err(e) => {
                    tracing::info!(
                        "selezen: parsealltask page={} error: {}",
                        task.page,
                        e.message
                    );
                    self.settle(&cycle_state, task.page, false);
                    errs += 1;
                    continue;
                }
            };
            processed += 1;
            if parsed == 0 {
                tracing::info!("selezen: parsealltask page={} empty (settling)", task.page);
                self.settle(&cycle_state, task.page, true);
                continue;
            }
            sum.fetched += parsed;
            sum.add(saved);
            tracing::info!(
                "selezen: parsealltask page={} fetched={parsed} added={} skipped={} failed={}",
                task.page,
                saved.added,
                saved.skipped,
                saved.failed
            );
            self.settle(&cycle_state, task.page, true);
        }
        let pending_left = cycle::count_pending_list(&mut self.lock_tasks(), &cycle_state);
        tracing::info!(
            "selezen: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{total}",
            cycle_state.cycle_id
        );
        tracing::info!(
            "selezen: parsealltask done processed={processed}/{} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            snapshot.len(),
            sum.fetched,
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        Ok("ok".into())
    }

    /// Отметка «пройдена сегодня» у страницы и запись задач.
    fn mark_page_today(&self, page: i64) -> Result<(), CronError> {
        let zone = self.ctx.local_zone();
        let mut tasks = self.lock_tasks();
        if let Some(task) = tasks.iter_mut().find(|t| t.page == page) {
            task.mark_today_in(&zone);
        }
        self.save_tasks(&tasks)
    }

    /// `ParseLatest`: первые `pages` страниц задач (0 и меньше — 5). Ответ —
    /// строки `page=N` для непустых страниц.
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
        snapshot.sort_by_key(|t| t.page);
        snapshot.truncate(usize::try_from(pages).unwrap_or(usize::MAX));

        let mut lines = Vec::new();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for task in &snapshot {
            self.delay().await;
            let (parsed, saved) = match self.parse_page(task.page).await {
                Ok(r) => r,
                Err(e) if e.not_authorized => {
                    tracing::info!(
                        "selezen: parselatest stopped at page={}: {}",
                        task.page,
                        e.message
                    );
                    return Err(e);
                }
                Err(e) => {
                    tracing::info!(
                        "selezen: parselatest page={} error: {}",
                        task.page,
                        e.message
                    );
                    errs += 1;
                    continue;
                }
            };
            processed += 1;
            if parsed == 0 {
                tracing::info!(
                    "selezen: parselatest page={} empty (marking today)",
                    task.page
                );
                let _ = self.mark_page_today(task.page);
                continue;
            }
            sum.fetched += parsed;
            sum.add(saved);
            self.mark_page_today(task.page)?;
            lines.push(format!("page={}", task.page));
        }
        tracing::info!(
            "selezen: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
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

fn tasks_path(ctx: &Ctx) -> PathBuf {
    cycle::tasks_path(&ctx.data_dir, TRACKER)
}

fn err_no_credentials() -> CronError {
    CronError::not_authorized("selezen: no cookie and no login credentials configured")
}

/// `parsePageHTML`: карточки каталога. Карточка без даты, ссылки, названия,
/// сидов, личей или размера пропускается, как и аниме.
pub fn parse_page_html(body: &str, now: GoTime) -> Vec<Torrent> {
    let body = replace_bad_names(body);
    let now = gotime::format_rfc3339_nano(now);
    let mut out = Vec::new();
    for row in ROW_SPLIT.split(&body).skip(1) {
        if row.trim().is_empty() || BAD_ANIME_MARKER.is_match(row) {
            continue;
        }
        let Some(create_time) = parse_create_time(&match_decode(&CREATE_TIME, row)) else {
            continue;
        };
        let Some(m) = CARD_URL_TITLE.captures(row) else {
            continue;
        };
        let url = m[1].trim().to_string();
        let title = html_unescape(&m[2]).trim().to_string();
        if url.is_empty() || !gostr::to_lower(&url).contains(".html") || title.is_empty() {
            continue;
        }
        let sid = match_decode(&SID, row).replace(' ', "");
        let pir = match_decode(&PIR, row).replace(' ', "");
        let size_name = match_decode(&SIZE_NAME, row)
            .replace("&nbsp;", " ")
            .trim()
            .to_string();
        if sid.is_empty() || pir.is_empty() || size_name.is_empty() {
            continue;
        }
        let (mut name, original, relased) = parse_names(&title);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        if name.trim().is_empty() {
            continue;
        }
        let name = name.trim().to_string();
        let original = original.trim().to_string();
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: types_for_row(row, &title, &url),
                url,
                title,
                sid: atoi(&sid),
                pir: atoi(&pir),
                size_name,
                create_time: gotime::format_rfc3339_nano(create_time),
                update_time: now.clone(),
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

/// `time.ParseInLocation("02.01.2006 15:04", s, time.UTC)`; нулевое время
/// (01.01.0001 00:00) — тоже отказ.
pub fn parse_create_time(s: &str) -> Option<GoTime> {
    let b = s.as_bytes();
    if b.len() != 16 || b[2] != b'.' || b[5] != b'.' || b[10] != b' ' || b[13] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = s.get(r)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let (day, month, year) = (num(0..2)?, num(3..5)?, num(6..10)?);
    let (hour, minute) = (num(11..13)?, num(14..16)?);
    let dt = jiff::civil::DateTime::new(
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
        i8::try_from(hour).ok()?,
        i8::try_from(minute).ok()?,
        0,
        0,
    )
    .ok()?;
    let ts = dt
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .ok()?
        .timestamp();
    let t = GoTime::from_unix(ts.as_second(), 0);
    (!t.is_zero()).then_some(t)
}

/// `parseNames`: (имя, оригинал, год) из «Имя / … / Оригинал (ГГГГ)» или
/// «Имя / Оригинал (ГГГГ)».
pub fn parse_names(title: &str) -> (String, String, i64) {
    for re in [&*MOVIE_MAIN, &*MOVIE_SHORT] {
        if let Some(m) = re.captures(title) {
            return (
                m[1].trim().to_string(),
                m[2].trim().to_string(),
                atoi(m[3].trim()),
            );
        }
    }
    (String::new(), String::new(), 0)
}

/// `fallbackName`: название до первой `[`, `/`, `(` или `|`.
pub fn fallback_name(title: &str) -> String {
    FALLBACK_SPLIT
        .splitn(title, 2)
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// `typesForRow`: мультфильм по разделу, сериал по «tvshows», `[S01]` или
/// `[1x05`, иначе фильм.
pub fn types_for_row(row: &str, title: &str, url: &str) -> Vec<String> {
    if MULT_MARKER.is_match(row) {
        return vec!["multfilm".into()];
    }
    if gostr::to_lower(title).contains("tvshows")
        || gostr::to_lower(url).contains("tvshows")
        || SERIAL_SEASON.is_match(title)
        || SERIAL_EPISODE.is_match(title)
    {
        return vec!["serial".into()];
    }
    vec!["movie".into()]
}

/// Номер раздачи из адреса (`/relizy-ot-selezen/<номер>-`).
pub fn item_id(url: &str) -> String {
    ITEM_ID
        .captures(url)
        .map(|m| m[1].trim().to_string())
        .unwrap_or_default()
}

/// Наибольший номер в ссылках пейджера, не меньше 1. Число, которое не
/// помещается в `int`, пропускается.
pub fn max_page(body: &str) -> i64 {
    PAGE_LINKS
        .captures_iter(body)
        .filter_map(|c| c[1].parse::<i64>().ok())
        .fold(1, i64::max)
}

/// `replaceBadNames`: NBSP и `&nbsp;` — пробел.
fn replace_bad_names(s: &str) -> String {
    s.replace('\u{a0}', " ").replace("&nbsp;", " ")
}

/// `matchDecode`: первая группа, разэкранированная, пробелы схлопнуты,
/// края обрезаны.
fn match_decode(re: &Regex, s: &str) -> String {
    re.captures(s)
        .and_then(|m| m.get(1))
        .map(|g| {
            CLEAN_SPACE
                .replace_all(&html_unescape(g.as_str()), " ")
                .trim()
                .to_string()
        })
        .unwrap_or_default()
}

/// `strconv.Atoi` по строке из цифр: переполнение — предел, как в Go.
fn atoi(digits: &str) -> i64 {
    digits.parse().unwrap_or(i64::MAX)
}

fn as_string(v: Option<&serde_json::Value>) -> String {
    ulov_filedb::as_string(v).into_owned()
}

/// `fileTime`: `updateTime`, иначе `createTime` записи, иначе «сейчас».
fn file_time(t: Option<&Torrent>) -> GoTime {
    t.and_then(|t| {
        ["updateTime", "createTime"].iter().find_map(|k| {
            let s = as_string(t.get(*k));
            let s = s.trim();
            if s.is_empty() {
                None
            } else {
                gotime::parse_rfc3339_strict(s)
            }
        })
    })
    .unwrap_or_else(GoTime::now)
}

#[cfg(test)]
#[path = "selezen_tests.rs"]
mod tests;
