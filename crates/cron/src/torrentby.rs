//! torrent.by — порт `cron/torrentby` из jacred-go.
//!
//! - Каталог открыт гостям целиком, вместе с magnet. Поэтому вход
//!   необязателен: без логина в конфиге парсер работает гостем, а неудачный
//!   вход не останавливает обход.
//! - Гостевая страница не отбрасывается. Протухшая сессия видна по меню
//!   аккаунта ([`Parser::logged_out`]); тогда кука сбрасывается, вход
//!   повторяется и страница запрашивается ещё раз, а если не вышло — читается
//!   гостевая. Повторный вход ограничен окном восстановления
//!   ([`LoginGate::begin_recovery`]), а не паузой после отказа: опасен как раз
//!   вход, который *удаётся*, а страница всё равно гостевая — ничего не
//!   падает, и пауза после отказа не взводится. В Go до этой правки гостевая
//!   страница давала «пусто», и `parsealltask` засчитывал её пройденной,
//!   теряя по 100 раздач с каждой.
//!
//! Отличия от Go:
//! - Вход — через общий [`Fetcher`](ulov_fetch::Fetcher) (POST без
//!   редиректов, отпечаток Chrome, прокси трекера), как у mazepa здесь.
//!   Go-шный torrentby входит отдельным `http.Client` с TLS-отпечатком Go.
//! - Разделы в `parsealltask` и `parselatest` обходятся по имени; в Go это
//!   обход карты.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, cookie_names, domain_from_host};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, gourl, search_name};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::logingate::LoginGate;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, html_unescape};
use crate::{CronError, Ctx, ParseResult, RunFlag};

pub const TRACKER: &str = "torrentby";

/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// Разделы, в порядке исходника Go (в нём же их обходит `parse`).
pub const CATEGORIES: [&str; 9] = [
    "films", "movies", "serials", "series", "tv", "humor", "cartoons", "anime", "sport",
];

static ROW_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r#"<tr class="ttable_col"#));
static CLEANUP_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[\n\r\t\x{00A0} ]+"));
static FIRST_NAME_PART: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|/|\(|\|)"));
static PAGE_ALL: LazyLock<Regex> = LazyLock::new(|| re(r#"href="\?page=([0-9]+)""#));
static PAGE_DOT: LazyLock<Regex> =
    LazyLock::new(|| re(r#"href="\?page=([0-9]+)"><span[^>]*>\s*\.\.\.\s*</span>"#));

static INLINE_YEAR: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / [^/]+ / ([^/\(]+) \(([0-9]{4})\)"));
static INLINE_YEAR_2: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / ([^/\(]+) \(([0-9]{4})\)"));
static INLINE_YEAR_3: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) (/ [^/\(]+)?\(([0-9]{4})\)"));
static INLINE_YEAR_4: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^([^/\(\[]+) / [^/]+ / [^/]+ / ([^/\(\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)")
});
static INLINE_YEAR_5: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+) / [^/]+ / ([^/\(\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static INLINE_YEAR_6: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static INLINE_YEAR_7: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static INLINE_YEAR_8: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / [^/]+ / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static INLINE_YEAR_9: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/]+) / ([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static INLINE_YEAR_10: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / [^/]+ / ([^/\(]+) \(([0-9]{4})(\)|-)"));
static INLINE_YEAR_11: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(]+) / ([^/\(]+) \(([0-9]{4})(\)|-)"));
static INLINE_YEAR_12: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\[]+) \[[^\]]+\] +\(([0-9]{4})(\)|-)"));
static INLINE_YEAR_13: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(]+) \(([0-9]{4})(\)|-)"));

static DATE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)>([0-9]{4}-[0-9]{2}-[0-9]{2})</td>"));
static URL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<a name="search_select" [^>]+ href="/([0-9]+/[^"]+)""#));
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<a name="search_select" [^>]*>([^<]+)</a>"#));
static SEED: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<font color="green">(?:&uarr;|↑)\s*([0-9]+)</font>"#));
static LEECH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<font color="red">(?:&darr;|↓)\s*([0-9]+)</font>"#));
static SIZE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<td style="white-space:nowrap;?">([0-9][^<]+)</td>"#));
static MAGNET: LazyLock<Regex> = LazyLock::new(|| re(r#"(?is)href="(magnet:\?xt=[^"]+)""#));

/// Зона дат в задачах (`time.LoadLocation("Asia/Jerusalem")`, без базы зон —
/// постоянные +02:00, как в Go).
fn task_zone() -> TimeZone {
    TimeZone::get("Asia/Jerusalem").unwrap_or_else(|_| {
        TimeZone::fixed(jiff::tz::Offset::from_seconds(2 * 3600).expect("offset"))
    })
}

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`: `parsealltask` по расписанию раз
    /// в несколько минут иначе шёл бы одновременно с многочасовым полным
    /// обходом, по одной сессии и одному пути входа.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    /// Кука входа (`dynCookie`); пусто — нет.
    session: Mutex<String>,
    gate: LoginGate,
    zone: TimeZone,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser::with_gate(ctx, LoginGate::new(TRACKER))
    }

    /// Свои окна входа — для тестов.
    pub fn with_gate(ctx: Arc<Ctx>, gate: LoginGate) -> Parser {
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        let p = Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            session: Mutex::new(String::new()),
            gate,
            zone: task_zone(),
        };
        // Срока у сохранённой куки нет: протухшую покажет сама страница.
        let (saved, _) = p.ctx.fetcher.sessions().load_auth(&p.domain());
        if !saved.is_empty() {
            *p.lock_session() = saved;
            tracing::info!("torrentby: loaded saved cookie from disk");
        }
        p
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.torrent_by.clone()
    }

    fn domain(&self) -> String {
        domain_from_host(&self.settings().host)
    }

    fn lock_session(&self) -> std::sync::MutexGuard<'_, String> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `cookie`: кука входа, иначе `cookie` из конфига, иначе файл
    /// `Data/temp/torrentby.cookie`.
    pub fn cookie(&self) -> String {
        let session = self.lock_session().clone();
        if !session.trim().is_empty() {
            return session;
        }
        let configured = self.settings().cookie;
        if !configured.trim().is_empty() {
            return configured.trim().to_string();
        }
        std::fs::read(self.ctx.temp_dir().join("torrentby.cookie"))
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default()
    }

    /// `takeLogin`: вход; успех — куки `uid` и `pass` в ответе.
    async fn take_login(&self) -> Result<(), CronError> {
        let ts = self.settings();
        let host = ts.host.trim_end_matches('/');
        if host.is_empty() || ts.login.u.trim().is_empty() {
            return Err(CronError::new("torrentby: no host or login configured"));
        }
        tracing::info!("torrentby: attempting login to {host} as {}", ts.login.u);
        // url.Values.Encode: ключи по алфавиту.
        let form = [
            ("login", "Вход"),
            ("password", ts.login.p.as_str()),
            ("username", ts.login.u.as_str()),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={}", gourl::query_escape(v.as_bytes())))
        .collect::<Vec<_>>()
        .join("&");
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            no_redirect: true,
            ..FetchOptions::default()
        };
        let res = match self
            .ctx
            .fetcher
            .request(&format!("{host}/login/"), &ts, opts)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::info!("torrentby: login error: {e}");
                return Err(CronError::new(e.to_string()));
            }
        };
        tracing::info!("torrentby: login response status={}", res.status);
        let cookie = res
            .set_cookies()
            .iter()
            .map(|line| line.split(';').next().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        if cookie.contains("uid=") && cookie.contains("pass=") {
            *self.lock_session() = cookie.clone();
            self.ctx
                .fetcher
                .sessions()
                .save_auth(&self.domain(), &cookie);
            tracing::info!("torrentby: login OK");
            return Ok(());
        }
        // Только имена: в таком ответе обычно приходит свежая сессия.
        tracing::info!(
            "torrentby: login FAILED — cookies set: [{}]",
            cookie_names(&[&cookie])
        );
        Err(CronError::not_authorized("torrentby: login failed"))
    }

    /// `ensureLogin`: входит, если куки нет; можно звать посреди обхода.
    ///
    /// Логин не настроен — не ошибка, в отличие от остальных трекеров со
    /// входом: гостевой режим здесь штатный. Ошибку операции только пишут в
    /// лог: каталог открыт, и обход без сессии всё равно принесёт раздачи.
    pub async fn ensure_login(&self) -> Result<(), CronError> {
        if !self.cookie().is_empty() {
            return Ok(());
        }
        if self.settings().login.u.trim().is_empty() {
            return Ok(());
        }
        self.gate.hold_off()?;
        self.gate.note(self.take_login().await)
    }

    /// `ensureLogin` в начале операции: отказ — запись в лог, обход идёт
    /// гостем.
    async fn login_or_guest(&self) {
        if let Err(e) = self.ensure_login().await {
            tracing::info!("torrentby: {e} — continuing as a guest, the catalog is public");
        }
    }

    /// `loggedOut`: страница отдана гостю. Формы входа на месте списка нет —
    /// список открыт, — поэтому с двух сторон: ссылки на выход нет, а на вход
    /// есть. Без логина в конфиге проверка выключена.
    pub fn logged_out(&self, body: &str) -> bool {
        if self.settings().login.u.trim().is_empty() {
            return false;
        }
        !body.contains("/logout") && body.contains("/login/")
    }

    /// `invalidateCookie`: забыть куку входа в памяти и на диске. Паузу после
    /// отказа не снимает.
    pub fn invalidate_cookie(&self) {
        self.lock_session().clear();
        self.ctx.fetcher.sessions().delete_auth(&self.domain());
    }

    /// `httpGet`: страница с кукой `cookie` вместо `cookie` из конфига.
    /// Код не 2xx — ошибка.
    async fn http_get(&self, url: &str, cookie: &str) -> Result<String, CronError> {
        let mut ts = self.settings();
        if !cookie.is_empty() {
            ts.cookie = cookie.to_string();
        }
        let res = self
            .ctx
            .fetcher
            .get(url, &ts)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Err(CronError::new(format!("torrentby status {}", res.status)));
        }
        Ok(res.text())
    }

    fn page_url(&self, cat: &str, page: i64) -> String {
        let base = request_host(&self.settings());
        format!("{}/{cat}/?page={page}", base.trim_end_matches('/'))
    }

    /// `parsePage`: раздачи страницы раздела.
    pub async fn parse_page(&self, cat: &str, page: i64) -> Result<Vec<Torrent>, CronError> {
        let url = self.page_url(cat, page);
        let body = self.http_get(&url, &self.cookie()).await?;
        if body.is_empty() {
            return Ok(Vec::new());
        }
        let mut normalized = replace_bad_names(&html_unescape(&body));
        if self.logged_out(&normalized) {
            normalized = self
                .recover_from_guest_page(&url, cat, page, normalized)
                .await;
        }
        let host = self.settings().host;
        Ok(parse_page_html(
            host.trim_end_matches('/'),
            cat,
            &normalized,
            GoTime::now(),
            &self.ctx.local_zone(),
        ))
    }

    /// `recoverFromGuestPage`: вход заново и повтор страницы. Вернёт
    /// страницу участника, если получится, иначе гостевую как есть.
    async fn recover_from_guest_page(
        &self,
        url: &str,
        cat: &str,
        page: i64,
        guest: String,
    ) -> String {
        if !self.gate.begin_recovery() {
            return guest;
        }
        tracing::info!("torrentby: cat={cat} page={page} served to a guest — re-authenticating");
        self.invalidate_cookie();
        if let Err(e) = self.ensure_login().await {
            tracing::info!(
                "torrentby: re-login failed ({e}) — parsing the guest page, the catalog is public"
            );
            return guest;
        }
        let body = match self.http_get(url, &self.cookie()).await {
            Ok(b) if !b.is_empty() => b,
            res => {
                let err = res
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "<nil>".into());
                tracing::info!(
                    "torrentby: re-fetch of cat={cat} page={page} failed ({err}) — parsing the guest page"
                );
                return guest;
            }
        };
        let normalized = replace_bad_names(&html_unescape(&body));
        if self.logged_out(&normalized) {
            tracing::info!(
                "torrentby: cat={cat} page={page} still served to a guest after a fresh login — parsing it anyway"
            );
            return guest;
        }
        tracing::info!("torrentby: re-login recovered cat={cat} page={page}");
        normalized
    }

    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        let log = self.settings().log;
        self.ctx.save(TRACKER, log, torrents).await
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `Parse`: страница `page` каждого раздела. Ошибка запроса останавливает
    /// обход.
    pub async fn parse(&self, page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        if self.settings().host.trim().is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }
        self.login_or_guest().await;

        let mut res = ParseResult::with_status("ok");
        let mut per_category = BTreeMap::new();
        for cat in CATEGORIES {
            let items = match self.parse_page(cat, page).await {
                Ok(v) => v,
                Err(e) => return Err((res, e)),
            };
            let n = items.len();
            res.fetched += n;
            per_category.insert(cat.to_string(), n);
            if n == 0 {
                continue;
            }
            let s = match self.save(items).await {
                Ok(s) => s,
                Err(e) => return Err((res, e)),
            };
            res.add(s);
            tracing::info!(
                "torrentby: cat={cat} fetched={n} added={} skipped={} failed={}",
                s.added,
                s.skipped,
                s.failed
            );
        }
        res.by_category = Some(Box::new(per_category));
        tracing::info!(
            "torrentby: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// Последняя страница раздела: из пейджера корня и дальше по ссылкам
    /// «...», пока они ведут вперёд. Ошибка запроса — конец поиска.
    ///
    /// Двоичным поиском последней непустой страницы, как в C# (`07b86a5`),
    /// это число не сокращается: на сайте пустые страницы идут вперемешку с
    /// непустыми (замер 2026-12-24, раздел series: на странице 70 — две
    /// строки, на 75 — ни одной, на 84–86 — по одной, на 87–90 — ни одной, на
    /// 95 — одна), и проба на пустой отрезала бы раздачи за ней.
    async fn max_page(&self, cat: &str) -> i64 {
        let base = request_host(&self.settings());
        let base = base.trim_end_matches('/');
        let mut max_page = 0;
        let mut next = -1;
        loop {
            let url = if next < 0 {
                format!("{base}/{cat}/")
            } else {
                format!("{base}/{cat}/?page={next}")
            };
            let Ok(body) = self.http_get(&url, &self.cookie()).await else {
                break;
            };
            for c in PAGE_ALL.captures_iter(&body) {
                if let Ok(n) = c[1].parse::<i64>()
                    && n > max_page
                {
                    max_page = n;
                }
            }
            let Some(c) = PAGE_DOT.captures(&body) else {
                break;
            };
            match c[1].parse::<i64>() {
                Ok(n) if n > next => next = n,
                _ => break,
            }
        }
        max_page
    }

    /// `UpdateTasksParse`: страницы разделов до последней. Страницы за
    /// последней убираются.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        self.login_or_guest().await;
        let mut found = Vec::new();
        for cat in CATEGORIES {
            found.push((cat, self.max_page(cat).await));
        }
        let mut tasks = self.lock_tasks();
        for (cat, max_page) in found {
            let mut pages: BTreeMap<i64, Task> = tasks
                .get(cat)
                .into_iter()
                .flatten()
                .map(|t| (t.page, t.clone()))
                .collect();
            for pg in 0..=max_page {
                pages.entry(pg).or_insert_with(|| Task {
                    update_time: NEVER.into(),
                    ..Task::new(pg)
                });
            }
            let mut merged: Vec<Task> = pages.into_values().collect();
            let pruned = cycle::prune_task_pages(&mut merged, max_page);
            if pruned > 0 {
                tracing::info!(
                    "torrentby: updatetasksparse cat={cat} maxPage={max_page} pruned={pruned} remaining={}",
                    merged.len()
                );
            }
            tasks.insert(cat.to_string(), merged);
        }
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    /// `settle`: итог страницы в цикле. Неудача тратит бюджет страницы.
    fn settle(&self, c: &Cycle, cat: &str, page: i64, ok: bool) {
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for t in list.iter_mut().filter(|t| t.page == page) {
                if cycle::note_attempt(TRACKER, t, Some(c), ok) && ok {
                    t.mark_today_in(&self.zone);
                }
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    /// Отмечает страницу пройденной сегодня и записывает задачи.
    fn mark_today(&self, cat: &str, page: i64) -> Result<(), CronError> {
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for t in list.iter_mut().filter(|t| t.page == page) {
                t.mark_today_in(&self.zone);
            }
        }
        self.save_tasks(&tasks)
    }

    /// `ParseAllTask`: все страницы задач, не пройденные в текущем цикле
    /// (`force` — все подряд).
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        self.login_or_guest().await;
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        if self.lock_tasks().is_empty() {
            tracing::info!("torrentby: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let (cycle, pending_at_start, total, snapshot) = {
            let mut tasks = self.lock_tasks();
            let zone = &self.zone;
            let (c, pending) =
                cycle::begin_cycle_with(&path, &mut tasks, true, |t| t.updated_today_in(zone));
            let total = cycle::slots_from_map(&mut tasks).0.len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (c, pending, total, tasks.clone())
        };
        let total_pages: usize = snapshot.values().map(Vec::len).sum();
        let delay = self.settings().parse_delay;

        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &snapshot {
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle)) {
                    continue;
                }
                self.ctx.delay(delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!(
                            "torrentby: parsealltask cat={cat} page={} error: {e}",
                            task.page
                        );
                        // Отказ сессии — не вина страницы, бюджет цикла он не
                        // тратит. Сейчас parse_page его не возвращает (гостевая
                        // страница читается), но правило то же, что у других
                        // парсеров.
                        if !e.not_authorized {
                            self.settle(&cycle, cat, task.page, false);
                        }
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "torrentby: parsealltask cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    self.settle(&cycle, cat, task.page, true);
                    continue;
                }
                let n = items.len();
                let s = match self.save(items).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::info!(
                            "torrentby: parsealltask cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "torrentby: parsealltask cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    s.added,
                    s.skipped,
                    s.failed
                );
                self.settle(&cycle, cat, task.page, true);
            }
        }
        let pending_left = cycle::count_pending(&mut self.lock_tasks(), &cycle);
        tracing::info!(
            "torrentby: parsealltask done processed={processed}/{total_pages} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            sum.fetched,
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        tracing::info!(
            "torrentby: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{total}",
            cycle.cycle_id
        );
        Ok("ok".into())
    }

    /// `ParseLatest`: первые `pages` страниц каждого раздела (по умолчанию 5).
    /// Ответ — `<раздел> - <страница>` по строке на страницу с раздачами,
    /// а если таких нет — `ok`.
    pub async fn parse_latest(&self, pages: i64) -> Result<String, CronError> {
        let Some(_latest) = RunFlag::try_take(&self.latest) else {
            return Ok("work".into());
        };
        self.login_or_guest().await;
        let pages = if pages <= 0 { 5 } else { pages };
        let mut snapshot = self.lock_tasks().clone();
        if snapshot.is_empty() {
            self.update_tasks_parse().await?;
            snapshot = self.lock_tasks().clone();
        }
        let delay = self.settings().parse_delay;
        let mut lines = Vec::new();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &mut snapshot {
            list.sort_by_key(|t| t.page);
            for task in list
                .iter()
                .take(usize::try_from(pages).unwrap_or(usize::MAX))
            {
                self.ctx.delay(delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!(
                            "torrentby: parselatest cat={cat} page={} error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "torrentby: parselatest cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    let _ = self.mark_today(cat, task.page);
                    continue;
                }
                let n = items.len();
                let s = match self.save(items).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::info!(
                            "torrentby: parselatest cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "torrentby: parselatest cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    s.added,
                    s.skipped,
                    s.failed
                );
                self.mark_today(cat, task.page)?;
                lines.push(format!("{cat} - {}", task.page));
            }
        }
        tracing::info!(
            "torrentby: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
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

/// `requestHost`: `alias`, если задан, иначе `host`.
fn request_host(ts: &TrackerSettings) -> String {
    if !ts.alias.trim().is_empty() {
        return ts.alias.trim().to_string();
    }
    ts.host.trim().to_string()
}

/// `replaceBadNames`.
pub fn replace_bad_names(s: &str) -> String {
    s.replace("Ванда/Вижн ", "ВандаВижн ")
        .replace('Ё', "Е")
        .replace('ё', "е")
}

/// Поле строки: первая группа, разэкранированная (второй раз — страница уже
/// разэкранирована целиком, как в Go), пробелы схлопнуты.
fn find(re: &Regex, row: &str) -> String {
    let Some(m) = re.captures(row).and_then(|c| c.get(1)) else {
        return String::new();
    };
    let s = html_unescape(m.as_str().trim());
    CLEANUP_SPACE
        .replace_all(&s, " ")
        .replace('\0', " ")
        .trim()
        .to_string()
}

/// `parsePageHTML`: строки страницы (уже разэкранированной). `local` — зона,
/// в которой читаются даты списка (`time.Local` у Go).
pub fn parse_page_html(
    host: &str,
    cat: &str,
    body: &str,
    now: GoTime,
    local: &TimeZone,
) -> Vec<Torrent> {
    let mut out = Vec::new();
    for row in ROW_SPLIT.split(body).skip(1) {
        if row.trim().is_empty() || !row.contains("magnet:?xt=urn") {
            continue;
        }
        let create_time = parse_create_time(&find(&DATE, row), local).or_else(|| {
            if row.contains(">Сегодня</td>") {
                Some(now)
            } else if row.contains(">Вчера</td>") {
                let n = now.unix_nanos() - 86_400 * 1_000_000_000;
                Some(GoTime::from_unix(
                    (n.div_euclid(1_000_000_000)) as i64,
                    (n.rem_euclid(1_000_000_000)) as i64,
                ))
            } else {
                None
            }
        });
        let Some(create_time) = create_time else {
            continue;
        };
        let url_path = find(&URL, row);
        let title = find(&TITLE, row);
        let sid = find(&SEED, row);
        let pir = find(&LEECH, row);
        let size_name = find(&SIZE, row);
        let magnet = find(&MAGNET, row);
        if [&url_path, &title, &sid, &pir, &size_name, &magnet]
            .iter()
            .any(|v| v.is_empty())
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
        let record = TorrentRecord {
            tracker_name: TRACKER.into(),
            types: types.iter().map(|t| t.to_string()).collect(),
            url: format!(
                "{}/{}",
                host.trim_end_matches('/'),
                url_path.trim_start_matches('/')
            ),
            title: title.clone(),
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
        };
        out.push(record.to_map());
    }
    out
}

/// `strconv.Atoi` строки цифр: переполнение — предел, как у Go.
fn atoi(digits: &str) -> i64 {
    digits.parse().unwrap_or(i64::MAX)
}

/// `parseCreateTime`: `ГГГГ-ММ-ДД` — полночь в зоне `local`. Несуществующая
/// дата (30 февраля) — `None`, как ошибка `time.ParseInLocation`.
fn parse_create_time(v: &str, local: &TimeZone) -> Option<GoTime> {
    let v = v.replace('-', " ");
    let v = v.trim();
    let b = v.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if b.len() != 10
        || b[4] != b' '
        || b[7] != b' '
        || !digits(0..4)
        || !digits(5..7)
        || !digits(8..10)
    {
        return None;
    }
    let year: i16 = v[0..4].parse().ok()?;
    let month: i8 = v[5..7].parse().ok()?;
    let day: i8 = v[8..10].parse().ok()?;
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

fn group(c: &regex::Captures<'_>, i: usize) -> String {
    c.get(i).map_or("", |m| m.as_str()).trim().to_string()
}

fn year(c: &regex::Captures<'_>, i: usize) -> i64 {
    c.get(i)
        .map_or(0, |m| m.as_str().trim().parse().unwrap_or(0))
}

/// `parseTitle`: имя, оригинальное имя и год — по правилам раздела.
pub fn parse_title(cat: &str, title: &str) -> (String, String, i64) {
    let full = |re: &Regex| {
        re.captures(title)
            .map(|c| (group(&c, 1), group(&c, 2), year(&c, 3)))
    };
    let no_original = |re: &Regex, y: usize| {
        re.captures(title)
            .map(|c| (group(&c, 1), String::new(), year(&c, y)))
    };
    let found = match cat {
        "films" => full(&INLINE_YEAR).or_else(|| full(&INLINE_YEAR_2)),
        "movies" => no_original(&INLINE_YEAR_3, 3),
        "serials" | "series" => full(&INLINE_YEAR_4)
            .or_else(|| full(&INLINE_YEAR_5))
            .or_else(|| full(&INLINE_YEAR_6))
            .or_else(|| no_original(&INLINE_YEAR_7, 2)),
        "cartoons" | "anime" | "tv" | "humor" | "sport" => {
            let brackets = title.contains('[') && title.contains(']');
            if title.contains(" / ") {
                if brackets {
                    full(&INLINE_YEAR_8).or_else(|| full(&INLINE_YEAR_9))
                } else {
                    full(&INLINE_YEAR_10).or_else(|| full(&INLINE_YEAR_11))
                }
            } else if brackets {
                no_original(&INLINE_YEAR_12, 2)
            } else {
                no_original(&INLINE_YEAR_13, 2)
            }
        }
        _ => None,
    };
    found.unwrap_or_default()
}

/// `typesForCategory`.
pub fn types_for_category(cat: &str) -> &'static [&'static str] {
    match cat {
        "films" | "movies" => &["movie"],
        "serials" | "series" => &["serial"],
        "tv" | "humor" => &["tvshow"],
        "cartoons" => &["multfilm", "multserial"],
        "anime" => &["anime"],
        "sport" => &["sport"],
        _ => &[],
    }
}

/// `fallbackName`: название до первой `[`, `/`, `(` или `|`.
fn fallback_name(title: &str) -> String {
    FIRST_NAME_PART
        .splitn(title, 2)
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

#[cfg(test)]
#[path = "torrentby_tests.rs"]
mod tests;
