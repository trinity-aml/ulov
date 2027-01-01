//! Парсеры трекеров — порт пакетов `cron/<трекер>` jacred-go — и их общая
//! обвязка: цикл `parsealltask` ([`cycle`]), запись в базу ([`save_torrents`]),
//! magnet из `.torrent` ([`torrent`]), разбор HTML ([`text`]), регулярные
//! выражения с классами Go ([`goregex`]), вход с паузой после отказа
//! ([`logingate`]).
//!
//! Маршруты `/cron/<трекер>/<операция>` разбирает [`Cron::run`]; HTTP-сервер
//! только запускает его отдельной задачей и пишет ответ.

pub mod anibelka;
pub mod anidub;
pub mod anifilm;
pub mod aniliberty;
pub mod animelayer;
pub mod anistar;
pub mod bitru;
pub mod cycle;
pub mod godate;
pub mod gojson;
/// Макрос `go_decode_struct!` живёт в `ulov-filedb`; здесь — для прежних путей.
pub use ulov_filedb::go_decode_struct;
pub mod goregex;
pub mod jobs;
pub mod kinozal;
pub mod knaben;
pub mod korsars;
pub mod leproduction;
pub mod logingate;
pub mod lostfilm;
pub mod mazepa;
pub mod megapeer;
pub mod nnmclub;
mod pauses;
pub mod record;
pub mod rudub;
pub mod rutor;
pub mod rutracker;
mod save;
pub mod selezen;
pub mod subsplease;
pub mod text;
pub mod toloka;
pub mod torrent;
pub mod torrentby;
pub mod ultradox;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use ulov_config::{Config, Trackers};
use ulov_fetch::Fetcher;
use ulov_filedb::Db;
use ulov_filedb::gourl::Values;

pub use pauses::PauseLog;
pub use save::{ParserLog, Saved, save_torrents};

/// Статус отказа авторизации (`core.StatusWorkLogin`).
pub const STATUS_WORK_LOGIN: &str = "work_login";

/// Текст `core.ErrNotAuthorized`.
pub const ERR_NOT_AUTHORIZED: &str = "not authorized";

/// Ошибка обхода. `not_authorized` — отказ авторизации
/// (`core.ErrNotAuthorized`): ответ 500 со статусом [`STATUS_WORK_LOGIN`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronError {
    pub message: String,
    pub not_authorized: bool,
}

impl CronError {
    pub fn new(message: impl Into<String>) -> CronError {
        CronError {
            message: message.into(),
            not_authorized: false,
        }
    }

    /// Отказ авторизации: `fmt.Errorf("<причина>: %w", core.ErrNotAuthorized)`.
    /// Причина называет трекер и что именно случилось.
    pub fn not_authorized(cause: impl std::fmt::Display) -> CronError {
        CronError {
            message: format!("{cause}: {ERR_NOT_AUTHORIZED}"),
            not_authorized: true,
        }
    }
}

impl std::fmt::Display for CronError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CronError {}

/// `cronErrorStatus`: статус ответа с ошибкой выводится из ошибки, а не из
/// того, что парсер оставил в результате. `ok` и пустой — `error`; статус,
/// выставленный намеренно (`cf-challenge`, `canceled`), проходит как есть.
pub fn cron_error_status(err: &CronError, status: &str) -> String {
    if err.not_authorized {
        return STATUS_WORK_LOGIN.into();
    }
    match status.trim() {
        "" | "ok" => "error".into(),
        _ => status.into(),
    }
}

/// Ответ маршрута `/cron`: код и JSON (`writeJSON`).
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
    /// Готовое тело, если порядок полей у Go не алфавитный: структура внутри
    /// карты (`{"tasks":{"12":[{"updateTime":…,"page":0}]}}`). Без него тело
    /// пишется из `body` с ключами по алфавиту, как карта у Go.
    pub raw: Option<String>,
}

impl Reply {
    pub fn ok(body: Value) -> Reply {
        Reply {
            status: 200,
            body,
            raw: None,
        }
    }

    /// Ошибка: 500, `error` и статус по [`cron_error_status`].
    pub fn error(err: &CronError, status: &str) -> Reply {
        Reply {
            status: 500,
            body: json!({"error": err.message, "status": cron_error_status(err, status)}),
            raw: None,
        }
    }

    /// `{"status":"ok","tasks":{…}}` — ответ `updatetasksparse`, который
    /// отдаёт сами задачи.
    pub fn tasks<T: serde::Serialize + ?Sized>(tasks: &T) -> Reply {
        // `writeJSON` — `json.NewEncoder(w).Encode`: `&` в ключах задач
        // kinozal («&d=2026&t=1») уходит как `\u0026`.
        let encoded =
            gojson::escape_html(&serde_json::to_string(tasks).unwrap_or_else(|_| "{}".into()));
        Reply {
            status: 200,
            body: json!({"status": "ok", "tasks": tasks}),
            raw: Some(format!("{{\"status\":\"ok\",\"tasks\":{encoded}}}\n")),
        }
    }
}

/// Итог `parse` (`ParseResult` парсеров).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseResult {
    pub fetched: usize,
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
    pub status: String,
    /// Строк по разделам (`PerCategory` у torrentby): пишется в ответ как
    /// `by_category` только через [`ParseResult::reply_by_category`].
    /// В `Box`, чтобы не раздувать ошибку `(ParseResult, CronError)`.
    pub by_category: Option<Box<BTreeMap<String, usize>>>,
}

impl ParseResult {
    pub fn with_status(status: &str) -> ParseResult {
        ParseResult {
            status: status.into(),
            ..ParseResult::default()
        }
    }

    pub fn add(&mut self, s: Saved) {
        self.added += s.added;
        self.updated += s.updated;
        self.skipped += s.skipped;
        self.failed += s.failed;
    }

    /// Ответ `/cron/<трекер>/parse`.
    pub fn reply(res: Result<ParseResult, (ParseResult, CronError)>) -> Reply {
        match res {
            Ok(r) => Reply::ok(r.body()),
            Err((r, e)) => Reply::error(&e, &r.status),
        }
    }

    /// Ответ `parse` со счётчиком `parsed` вместо `fetched` (animelayer,
    /// selezen).
    pub fn reply_parsed(res: Result<ParseResult, (ParseResult, CronError)>) -> Reply {
        match res {
            Ok(r) => Reply::ok(json!({
                "status": r.status,
                "parsed": r.fetched,
                "added": r.added,
                "updated": r.updated,
                "skipped": r.skipped,
                "failed": r.failed,
                "text": format!(
                    "parsed={} +{} ~{} ={} failed={}",
                    r.fetched, r.added, r.updated, r.skipped, r.failed
                ),
            })),
            Err((r, e)) => Reply::error(&e, &r.status),
        }
    }

    /// Ответ `parse` без `text` (nnmclub): только статус и счётчики.
    pub fn reply_counts(res: Result<ParseResult, (ParseResult, CronError)>) -> Reply {
        match res {
            Ok(r) => {
                let mut body = r.body();
                if let Some(o) = body.as_object_mut() {
                    o.remove("text");
                }
                Reply::ok(body)
            }
            Err((r, e)) => Reply::error(&e, &r.status),
        }
    }

    /// Ответ `parse` с `by_category` (torrentby). Без разбивки — `null`, как
    /// у Go для нулевой карты.
    pub fn reply_by_category(res: Result<ParseResult, (ParseResult, CronError)>) -> Reply {
        match res {
            Ok(r) => {
                let mut body = r.body();
                body["by_category"] = json!(r.by_category);
                Reply::ok(body)
            }
            Err((r, e)) => Reply::error(&e, &r.status),
        }
    }

    fn body(&self) -> Value {
        json!({
            "status": self.status,
            "fetched": self.fetched,
            "added": self.added,
            "updated": self.updated,
            "skipped": self.skipped,
            "failed": self.failed,
            "text": format!("fetched={} +{} ~{} ={} failed={}", self.fetched, self.added, self.updated, self.skipped, self.failed),
        })
    }
}

/// Общее для всех парсеров: база, клиент, каталог `Data` и конфиг.
pub struct Ctx {
    pub db: Arc<Db>,
    pub fetcher: Arc<Fetcher>,
    pub data_dir: PathBuf,
    cfg: RwLock<Arc<Config>>,
    fixed_pauses: AtomicBool,
    /// Зашитые паузы, пропущенные после [`Ctx::skip_fixed_pauses`].
    skipped_pauses: Mutex<Vec<Duration>>,
    /// Журнал вместо ожидания ([`Ctx::record_pauses`]).
    pause_log: RwLock<Option<Arc<PauseLog>>>,
    local: RwLock<jiff::tz::TimeZone>,
    /// `init.yaml`: туда пишется найденное зеркало трекера.
    config_path: OnceLock<PathBuf>,
}

impl Ctx {
    pub fn new(
        cfg: Config,
        db: Arc<Db>,
        fetcher: Arc<Fetcher>,
        data_dir: impl Into<PathBuf>,
    ) -> Ctx {
        Ctx {
            db,
            fetcher,
            data_dir: data_dir.into(),
            cfg: RwLock::new(Arc::new(cfg)),
            fixed_pauses: AtomicBool::new(true),
            skipped_pauses: Mutex::default(),
            pause_log: RwLock::default(),
            local: RwLock::new(jiff::tz::TimeZone::system()),
            config_path: OnceLock::new(),
        }
    }

    /// Местная зона — Go-шный `time.Local`: в ней torrentby читает даты
    /// списка. По умолчанию — зона системы.
    pub fn local_zone(&self) -> jiff::tz::TimeZone {
        self.local
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Для тестов: своя местная зона, чтобы эталон не зависел от машины.
    pub fn set_local_zone(&self, tz: jiff::tz::TimeZone) {
        *self.local.write().unwrap_or_else(PoisonError::into_inner) = tz;
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_config(&self, cfg: Config) {
        *self.cfg.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(cfg);
    }

    /// Где лежит `init.yaml`. Не задано — найденное зеркало не записывается.
    pub fn set_config_path(&self, path: impl Into<PathBuf>) {
        let _ = self.config_path.set(path.into());
    }

    /// Новый `host` трекера в `init.yaml`; процесс перечитает файл сам.
    pub(crate) async fn save_tracker_host(
        &self,
        section: &'static str,
        host: &str,
    ) -> Result<(), String> {
        let path = self.config_path.get().cloned().ok_or("no init.yaml")?;
        let host = host.to_string();
        tokio::task::spawn_blocking(move || ulov_config::save_tracker_host(&path, section, &host))
            .await
            .map_err(|e| e.to_string())?
    }

    /// `isDisabled`: трекер в `disable_trackers`.
    pub fn is_disabled(&self, tracker: &str) -> bool {
        self.config()
            .disable_trackers
            .iter()
            .any(|v| ulov_filedb::gostr::equal_fold(v.trim(), tracker))
    }

    /// Пауза `parseDelay` между запросами к трекеру, в миллисекундах.
    pub async fn delay(&self, ms: i64) {
        if ms > 0 {
            self.pause(Duration::from_millis(ms as u64)).await;
        }
    }

    /// Пауза, зашитая в парсере (а не `parseDelay` из конфига): у mazepa
    /// 800 мс между страницами и 300 мс после каждого `.torrent`.
    pub async fn fixed_pause(&self, d: Duration) {
        if self.fixed_pauses.load(Ordering::Relaxed) {
            self.pause(d).await;
        } else {
            self.skipped_pauses
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(d);
        }
    }

    /// Ждёт `d`; с журналом — только записывает.
    async fn pause(&self, d: Duration) {
        match self.pause_log() {
            Some(log) => log.pause(d),
            None => tokio::time::sleep(d).await,
        }
    }

    /// Часы для промежутков между запросами (bitru); с журналом — его часы.
    pub(crate) fn now(&self) -> Instant {
        self.pause_log().map_or_else(Instant::now, |log| log.now())
    }

    fn pause_log(&self) -> Option<Arc<PauseLog>> {
        self.pause_log
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Для тестов: не ждать никаких пауз, ни `parseDelay`, ни зашитых, а
    /// записывать их в `log`.
    pub fn record_pauses(&self, log: Arc<PauseLog>) {
        *self
            .pause_log
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(log);
    }

    /// Для тестов: не ждать зашитых пауз. `parseDelay` из конфига остаётся.
    pub fn skip_fixed_pauses(&self) {
        self.fixed_pauses.store(false, Ordering::Relaxed);
    }

    /// Для тестов: пропущенные паузы по порядку (и забыть их).
    pub fn take_skipped_pauses(&self) -> Vec<Duration> {
        std::mem::take(
            &mut *self
                .skipped_pauses
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// [`save_torrents`] в пуле блокирующих задач; журнал — если включены
    /// `log_parsers` и `log` трекера.
    pub async fn save(
        &self,
        tracker: &'static str,
        log: bool,
        torrents: Vec<ulov_filedb::Torrent>,
    ) -> Result<Saved, CronError> {
        let cfg = self.config();
        let db = self.db.clone();
        let plog = ParserLog::new(tracker, &self.log_dir(), cfg.log_parsers && log);
        let attempt = cfg.tracks_attempt;
        tokio::task::spawn_blocking(move || save_torrents(&db, tracker, torrents, attempt, &plog))
            .await
            .map_err(|e| CronError::new(e.to_string()))?
            .map_err(CronError::new)
    }

    fn log_dir(&self) -> PathBuf {
        self.db.data_dir().join("log")
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.data_dir.join("temp")
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

/// Имена трекеров в маршрутах `/cron` (`trackerNames`): секции конфига в нижнем
/// регистре. `bitruapi` — прежний адрес bitru: парсер один, и имя у него одно.
pub fn known_tracker(name: &str) -> Option<String> {
    let name = if name == "bitruapi" { "bitru" } else { name };
    Trackers::NAMES
        .iter()
        .map(|n| n.to_ascii_lowercase())
        .find(|n| n == name)
}

/// Флаг «обход идёт» (`busy`): занят — `None`, иначе флаг снимается, когда
/// значение уходит из области видимости.
pub(crate) struct RunFlag<'a>(&'a AtomicBool);

impl<'a> RunFlag<'a> {
    pub(crate) fn try_take(flag: &'a AtomicBool) -> Option<RunFlag<'a>> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| RunFlag(flag))
    }
}

impl Drop for RunFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Все перенесённые парсеры.
pub struct Cron {
    ctx: Arc<Ctx>,
    anibelka: Arc<anibelka::Parser>,
    mazepa: Arc<mazepa::Parser>,
    torrentby: Arc<torrentby::Parser>,
    nnmclub: Arc<nnmclub::Parser>,
    rutor: Arc<rutor::Parser>,
    rutracker: Arc<rutracker::Parser>,
    kinozal: Arc<kinozal::Parser>,
    toloka: Arc<toloka::Parser>,
    ultradox: Arc<ultradox::Parser>,
    rudub: Arc<rudub::Parser>,
    animelayer: Arc<animelayer::Parser>,
    bitru: Arc<bitru::Parser>,
    anidub: Arc<anidub::Parser>,
    anifilm: Arc<anifilm::Parser>,
    leproduction: Arc<leproduction::Parser>,
    lostfilm: Arc<lostfilm::Parser>,
    megapeer: Arc<megapeer::Parser>,
    korsars: Arc<korsars::Parser>,
    aniliberty: Arc<aniliberty::Parser>,
    knaben: Arc<knaben::Parser>,
    anistar: Arc<anistar::Parser>,
    selezen: Arc<selezen::Parser>,
    subsplease: Arc<subsplease::Parser>,
}

impl Cron {
    pub fn new(
        cfg: Config,
        db: Arc<Db>,
        fetcher: Arc<Fetcher>,
        data_dir: impl Into<PathBuf>,
    ) -> Arc<Cron> {
        let ctx = Arc::new(Ctx::new(cfg, db, fetcher, data_dir));
        Arc::new(Cron {
            anibelka: Arc::new(anibelka::Parser::new(ctx.clone())),
            mazepa: Arc::new(mazepa::Parser::new(ctx.clone())),
            torrentby: Arc::new(torrentby::Parser::new(ctx.clone())),
            nnmclub: Arc::new(nnmclub::Parser::new(ctx.clone())),
            rutor: Arc::new(rutor::Parser::new(ctx.clone())),
            rutracker: Arc::new(rutracker::Parser::new(ctx.clone())),
            kinozal: Arc::new(kinozal::Parser::new(ctx.clone())),
            toloka: Arc::new(toloka::Parser::new(ctx.clone())),
            ultradox: Arc::new(ultradox::Parser::new(ctx.clone())),
            rudub: Arc::new(rudub::Parser::new(ctx.clone())),
            animelayer: Arc::new(animelayer::Parser::new(ctx.clone())),
            bitru: Arc::new(bitru::Parser::new(ctx.clone())),
            anidub: Arc::new(anidub::Parser::new(ctx.clone())),
            anifilm: Arc::new(anifilm::Parser::new(ctx.clone())),
            leproduction: Arc::new(leproduction::Parser::new(ctx.clone())),
            lostfilm: Arc::new(lostfilm::Parser::new(ctx.clone())),
            megapeer: Arc::new(megapeer::Parser::new(ctx.clone())),
            korsars: Arc::new(korsars::Parser::new(ctx.clone())),
            aniliberty: Arc::new(aniliberty::Parser::new(ctx.clone())),
            knaben: Arc::new(knaben::Parser::new(ctx.clone())),
            anistar: Arc::new(anistar::Parser::new(ctx.clone())),
            selezen: Arc::new(selezen::Parser::new(ctx.clone())),
            subsplease: Arc::new(subsplease::Parser::new(ctx.clone())),
            ctx,
        })
    }

    pub fn ctx(&self) -> &Arc<Ctx> {
        &self.ctx
    }

    /// Новый конфиг парсерам и клиенту (`UpdateConfig`).
    pub fn update_config(&self, cfg: Config) {
        self.ctx.fetcher.update_config(cfg.clone());
        self.ctx.set_config(cfg);
    }

    /// Есть ли обработчик у `/cron/<tracker>/<op>`.
    pub fn has_route(&self, tracker: &str, op: &str) -> bool {
        if tracker == "lostfilm" {
            return matches!(
                op,
                "parse" | "parsepages" | "parseseasonpacks" | "verifypage" | "stats"
            );
        }
        // У rudub, animelayer, aniliberty, knaben, anistar, anidub, anifilm,
        // leproduction и megapeer в Go только `parse`.
        if matches!(
            tracker,
            "rudub"
                | "animelayer"
                | "aniliberty"
                | "knaben"
                | "anistar"
                | "anidub"
                | "anifilm"
                | "leproduction"
                | "megapeer"
        ) {
            return op == "parse";
        }
        // У subsplease — лента и обход каталога, задач нет.
        if tracker == "subsplease" {
            return matches!(op, "parse" | "parseshows");
        }
        // Прежний адрес bitru: раздачи и так берутся из API.
        if tracker == "bitruapi" {
            return matches!(op, "parse" | "parsefromdate");
        }
        matches!(
            tracker,
            "anibelka"
                | "mazepa"
                | "torrentby"
                | "nnmclub"
                | "rutor"
                | "rutracker"
                | "kinozal"
                | "toloka"
                | "ultradox"
                | "selezen"
                | "bitru"
                | "korsars"
        ) && matches!(
            op,
            "parse" | "updatetasksparse" | "parsealltask" | "parselatest"
        )
    }

    /// Выполняет `/cron/<tracker>/<op>`. Неизвестный маршрут — `None`.
    ///
    /// Обход идёт, пока не кончится, даже если клиент уже отключился: сервер
    /// запускает это отдельной задачей.
    pub async fn run(&self, tracker: &str, op: &str, q: &Values) -> Option<Reply> {
        let p = &self.anibelka;
        let mz = &self.mazepa;
        let tb = &self.torrentby;
        let nn = &self.nnmclub;
        let rt = &self.rutor;
        let rk = &self.rutracker;
        let kz = &self.kinozal;
        let tk = &self.toloka;
        let ux = &self.ultradox;
        let rd = &self.rudub;
        let al = &self.animelayer;
        let sz = &self.selezen;
        let sp = &self.subsplease;
        let br = &self.bitru;
        let lb = &self.aniliberty;
        let ad = &self.anidub;
        let af = &self.anifilm;
        let lp = &self.leproduction;
        let lf = &self.lostfilm;
        let mp = &self.megapeer;
        let ks = &self.korsars;
        let kn = &self.knaben;
        let ast = &self.anistar;
        Some(match (tracker, op) {
            ("anibelka", "parse") => ParseResult::reply(p.parse(query_int(q, "page", 0)).await),
            ("anibelka", "updatetasksparse") => match p.update_tasks_parse().await {
                Ok(tasks) => Reply::ok(json!({
                    "status": "ok",
                    "sections": tasks.len(),
                    "pages": tasks.values().map(Vec::len).sum::<usize>(),
                })),
                Err(e) => Reply::error(&e, ""),
            },
            ("anibelka", "parsealltask") => status_reply(
                p.parse_all_task(query_bool(&q.get("force")))
                    .await
                    .map(String::from),
            ),
            ("anibelka", "parselatest") => status_reply(
                p.parse_latest(query_int(q, "pages", 1))
                    .await
                    .map(String::from),
            ),
            ("mazepa", "parse") => ParseResult::reply(mz.parse().await),
            ("mazepa", "updatetasksparse") => match mz.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("mazepa", "parsealltask") => {
                status_reply(mz.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("mazepa", "parselatest") => {
                status_reply(mz.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("torrentby", "parse") => {
                ParseResult::reply_by_category(tb.parse(query_int(q, "page", 0)).await)
            }
            ("torrentby", "updatetasksparse") => match tb.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("torrentby", "parsealltask") => {
                text_reply(tb.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("torrentby", "parselatest") => {
                text_reply(tb.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("nnmclub", "parse") => {
                ParseResult::reply_counts(nn.parse(query_int(q, "page", 0)).await)
            }
            ("nnmclub", "updatetasksparse") => match nn.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("nnmclub", "parsealltask") => {
                status_reply(nn.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("nnmclub", "parselatest") => {
                status_reply(nn.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("rutor", "parse") => {
                ParseResult::reply_by_category(rt.parse(query_int(q, "page", 0)).await)
            }
            ("rutor", "updatetasksparse") => match rt.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("rutor", "parsealltask") => {
                status_reply(rt.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("rutor", "parselatest") => {
                status_reply(rt.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("rutracker", "parse") => {
                rutracker::Parsed::reply(rk.parse(query_int(q, "page", 0)).await)
            }
            ("rutracker", "updatetasksparse") => match rk.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("rutracker", "parsealltask") => {
                text_reply(rk.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("rutracker", "parselatest") => {
                text_reply(rk.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("kinozal", "parse") => {
                ParseResult::reply_by_category(kz.parse(query_int(q, "page", 0)).await)
            }
            ("kinozal", "updatetasksparse") => match kz.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("kinozal", "parsealltask") => {
                text_reply(kz.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("kinozal", "parselatest") => {
                text_reply(kz.parse_latest(query_int(q, "pages", 100)).await)
            }
            ("toloka", "parse") => {
                ParseResult::reply_by_category(tk.parse(query_int(q, "page", 0)).await)
            }
            ("toloka", "updatetasksparse") => match tk.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("toloka", "parsealltask") => {
                text_reply(tk.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("toloka", "parselatest") => {
                text_reply(tk.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("ultradox", "parse") => {
                ParseResult::reply_by_category(ux.parse(query_int(q, "page", 0)).await)
            }
            ("ultradox", "updatetasksparse") => match ux.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("ultradox", "parsealltask") => {
                text_reply(ux.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("ultradox", "parselatest") => {
                text_reply(ux.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("rudub", "parse") => {
                ParseResult::reply(rd.parse(query_int(q, "limit_page", 10)).await)
            }
            ("animelayer", "parse") => {
                ParseResult::reply_parsed(al.parse(query_int(q, "maxpage", 1)).await)
            }
            ("selezen", "parse") => ParseResult::reply_parsed(
                sz.parse(query_int(q, "parseFrom", 0), query_int(q, "parseTo", 0))
                    .await,
            ),
            ("selezen", "updatetasksparse") => match sz.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("selezen", "parsealltask") => {
                status_reply(sz.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("selezen", "parselatest") => {
                status_reply(sz.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("subsplease", "parse") => ParseResult::reply(sp.parse(query_int(q, "pages", 2)).await),
            ("subsplease", "parseshows") => ParseResult::reply(
                sp.parse_shows(
                    query_int(q, "limit", 50),
                    ulov_filedb::gostr::equal_fold(q.get("reset").trim(), "true"),
                )
                .await,
            ),
            ("aniliberty", "parse") => aniliberty::reply(
                lb.parse(query_int(q, "parseFrom", 0), query_int(q, "parseTo", 0))
                    .await,
            ),
            ("anidub", "parse") => anidub::reply(
                ad.parse(query_int(q, "parseFrom", 0), query_int(q, "parseTo", 0))
                    .await,
            ),
            ("anifilm", "parse") => anifilm::reply(af.parse(query_bool(&q.get("fullparse"))).await),
            ("lostfilm", "parse") => lostfilm::parse_reply(lf.parse().await),
            ("lostfilm", "parsepages") => lostfilm::parse_reply(
                lf.parse_pages(query_int(q, "pageFrom", 1), query_int(q, "pageTo", 1))
                    .await,
            ),
            ("lostfilm", "parseseasonpacks") => {
                lostfilm::season_packs_reply(lf.parse_season_packs(&q.get("series")).await)
            }
            ("lostfilm", "verifypage") => {
                lostfilm::verify_reply(lf.verify_page(&q.get("series")).await)
            }
            ("lostfilm", "stats") => lostfilm::stats_reply(lf.stats()),
            ("megapeer", "parse") => megapeer::reply(mp.parse(query_int(q, "maxpage", 1)).await),
            ("korsars", "parse") => {
                rutracker::Parsed::reply(ks.parse(query_int(q, "page", 0)).await)
            }
            ("korsars", "updatetasksparse") => match ks.update_tasks_parse().await {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("korsars", "parsealltask") => {
                text_reply(ks.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("korsars", "parselatest") => {
                text_reply(ks.parse_latest(query_int(q, "pages", 5)).await)
            }
            ("leproduction", "parse") => {
                leproduction::reply(lp.parse(query_int(q, "limit_page", 0)).await)
            }
            ("anistar", "parse") => {
                let mut lp = query_int(q, "limit_page", 0);
                if lp == 0 {
                    lp = query_int(q, "limitPage", 0);
                }
                anistar::reply(ast.parse(lp).await)
            }
            ("knaben", "parse") => ParseResult::reply(
                kn.parse(knaben::Query {
                    from: query_int(q, "from", 0),
                    size: query_int(q, "size", 300),
                    pages: query_int(q, "pages", 1),
                    query: q.first("query").unwrap_or_default().to_vec(),
                    hours: query_int(q, "hours", 0),
                    order_by: q.get("orderBy"),
                    categories: q.get("categories"),
                    api_version: query_int(q, "api", 1),
                    trackers: q.get("trackers"),
                })
                .await,
            ),
            ("bitru" | "bitruapi", "parse") => ParseResult::reply(br.parse().await),
            ("bitruapi", "parsefromdate") => {
                ParseResult::reply(br.parse_from_date(&q.get("lastnewtor")).await)
            }
            ("bitru", "updatetasksparse") => match br.update_tasks_parse() {
                Ok(tasks) => Reply::tasks(&tasks),
                Err(e) => Reply::error(&e, ""),
            },
            ("bitru", "parsealltask") => {
                ParseResult::reply(br.parse_all_task(query_bool(&q.get("force"))).await)
            }
            ("bitru", "parselatest") => {
                ParseResult::reply(br.parse_latest(query_int(q, "pages", 5)).await)
            }
            _ => return None,
        })
    }
}

/// Ответ операций, которые возвращают строку: `{"status": …}`.
fn status_reply(res: Result<String, CronError>) -> Reply {
    match res {
        Ok(s) => Reply::ok(json!({"status": s})),
        Err(e) => Reply::error(&e, ""),
    }
}

/// То же, но строка — в `text`: `{"status":"ok","text": …}`.
fn text_reply(res: Result<String, CronError>) -> Reply {
    match res {
        Ok(s) => Reply::ok(json!({"status": "ok", "text": s})),
        Err(e) => Reply::error(&e, ""),
    }
}

/// `parseOptionalInt`: нет параметра — `def`, иначе `strconv.Atoi` после
/// обрезки (ошибка — 0, переполнение — предел).
pub fn query_int(q: &Values, key: &str, def: i64) -> i64 {
    let v = q.get(key);
    if v.is_empty() {
        return def;
    }
    let s = v.trim();
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    match digits.parse::<i64>() {
        Ok(n) if neg => -n,
        Ok(n) => n,
        Err(_) if neg => i64::MIN,
        Err(_) => i64::MAX,
    }
}

/// `strconv.ParseBool` с отброшенной ошибкой.
pub fn query_bool(v: &str) -> bool {
    matches!(v, "1" | "t" | "T" | "TRUE" | "true" | "True")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_status_comes_from_the_error() {
        let e = CronError::new("boom");
        assert_eq!(cron_error_status(&e, "ok"), "error");
        assert_eq!(cron_error_status(&e, ""), "error");
        assert_eq!(cron_error_status(&e, "cf-challenge"), "cf-challenge");
        let e = CronError::not_authorized("x: login failed");
        assert_eq!(e.message, "x: login failed: not authorized");
        assert_eq!(cron_error_status(&e, "ok"), STATUS_WORK_LOGIN);
        let r = Reply::error(&e, "ok");
        assert_eq!(r.status, 500);
        assert_eq!(r.body["status"], STATUS_WORK_LOGIN);
    }

    /// Без журнала паузы настоящие. Остальные тесты сверяют только журнал, и
    /// без этой проверки `delay`, который ничего не ждёт, прошёл бы мимо них.
    /// Верхней границы нет: под нагрузкой она ложно падает.
    #[tokio::test]
    async fn pauses_really_wait_unless_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::defaults();
        let db = Arc::new(Db::open(cfg.clone(), dir.path()).unwrap());
        let fetcher = Fetcher::new(
            cfg.clone(),
            dir.path(),
            Arc::new(ulov_fetch::HttpFlare::new("http://127.0.0.1:9")),
        );
        let ctx = Ctx::new(cfg, db, fetcher, dir.path());
        let ms = Duration::from_millis;

        let started = Instant::now();
        ctx.delay(120).await;
        assert!(started.elapsed() >= ms(120), "delay");
        let started = Instant::now();
        ctx.fixed_pause(ms(130)).await;
        assert!(started.elapsed() >= ms(130), "fixed_pause");
        // Часы без журнала — настоящие.
        let at = ctx.now();
        std::thread::sleep(ms(20));
        assert!(ctx.now() - at >= ms(20));

        // С журналом не ждётся ничего: час прошёл бы только по его часам.
        let log: Arc<PauseLog> = Arc::default();
        ctx.record_pauses(log.clone());
        let at = ctx.now();
        ctx.delay(3_600_000).await;
        log.request("/page");
        ctx.fixed_pause(ms(250)).await;
        ctx.delay(0).await;
        ctx.delay(-5).await;
        assert_eq!(ctx.now() - at, ms(3_600_250));
        log.advance(ms(50));
        assert_eq!(ctx.now() - at, ms(3_600_300));
        assert_eq!(log.take(), ["pause 3600000", "/page", "pause 250"]);
        assert!(log.take().is_empty());
    }

    #[test]
    fn tracker_names() {
        let names = [
            "anibelka",
            "anidub",
            "anifilm",
            "aniliberty",
            "animelayer",
            "anistar",
            "bitru",
            "kinozal",
            "knaben",
            "korsars",
            "leproduction",
            "lostfilm",
            "mazepa",
            "megapeer",
            "nnmclub",
            "rudub",
            "rutor",
            "rutracker",
            "selezen",
            "subsplease",
            "toloka",
            "torrentby",
            "ultradox",
        ];
        for n in names {
            assert_eq!(known_tracker(n).as_deref(), Some(n));
        }
        assert_eq!(Trackers::NAMES.len(), names.len());
        assert_eq!(known_tracker("bitruapi").as_deref(), Some("bitru"));
        assert_eq!(known_tracker("maintenance"), None);
        assert_eq!(known_tracker("viruseproject"), None);
    }

    #[test]
    fn query_helpers() {
        let q =
            ulov_filedb::gourl::parse_query("page=+3&bad=x&big=99999999999999999999&force=True");
        assert_eq!(query_int(&q, "page", 0), 3);
        assert_eq!(query_int(&q, "bad", 7), 0);
        assert_eq!(query_int(&q, "none", 7), 7);
        assert_eq!(query_int(&q, "big", 0), i64::MAX);
        assert!(query_bool(&q.get("force")));
        assert!(!query_bool("yes"));
    }
}
