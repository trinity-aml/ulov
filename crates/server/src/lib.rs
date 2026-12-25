//! HTTP-сервер Ulov — порт пакета `server` из jacred-go.
//!
//! Маршрутизация своя, а не `axum::Router`: путь сначала переводится в нижний
//! регистр, как в Go-шной прослойке, и только потом выбирается обработчик
//! (`mux.rs`, как `http.ServeMux`), а прослойка (CORS, закрытые пути, ключи)
//! должна видеть все запросы, включая неизвестные. axum здесь — только транспорт.

mod admin;
mod api;
mod backup;
mod cache;
mod crontab;
mod dev;
mod fields;
pub mod gojson;
mod idsearch;
mod kpimdb;
pub mod maintain;
mod mux;
mod parsers;
mod prowlarr;
pub mod runs;
pub mod scheduler;
pub mod searchquery;
mod statics;
pub mod stats;
mod sync;
pub mod synccron;
mod torznab;
pub mod torznablang;
pub mod trackerscron;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use serde_json::{Value, json};
use ulov_config::Config;
use ulov_cron::Cron;
use ulov_cron::jobs::{self, JobLimits};
use ulov_fetch::{CfAuto, SessionStore};
use ulov_filedb::gourl::{self, Values};
use ulov_filedb::tracks::TracksDb;
use ulov_filedb::{Db, GoTime};

use crate::cache::SearchCache;
use crate::runs::{RunStore, TrackerRun};

/// Версия для `/version` (`VersionInfo`). Без сведений о сборке — `dev` и `unknown`.
#[derive(Debug, Clone)]
pub struct VersionInfo {
    pub version: String,
    pub git_sha: String,
    pub git_branch: String,
    pub build_date: String,
}

impl VersionInfo {
    fn to_json(&self) -> Value {
        json!({
            "version": self.version,
            "gitSha": self.git_sha,
            "gitBranch": self.git_branch,
            "buildDate": self.build_date,
        })
    }
}

/// Правила сторожа по имени операции (`jobLimits`).
type JobLimitsFn = dyn Fn(&str) -> JobLimits + Send + Sync;

pub struct Server {
    config: RwLock<Arc<Config>>,
    pub db: Arc<Db>,
    pub tracks: Arc<TracksDb>,
    pub version: VersionInfo,
    cache: SearchCache,
    kp: kpimdb::Resolver,
    jsondb_save_work: AtomicBool,
    /// Парсеры для `/cron/*`; без них эти маршруты — 404.
    cron: OnceLock<Arc<Cron>>,
    /// Итоги запусков `/cron/*` (`Data/temp/tracker_runs.json`).
    pub runs: RunStore,
    /// `Last-Modified` встроенных файлов `wwwroot`: время запуска с точностью до секунды.
    build_time: GoTime,
    /// Каталог `wwwroot` на диске, главнее встроенного (`WWWRoot`).
    wwwroot: OnceLock<PathBuf>,
    work_dir: OnceLock<PathBuf>,
    cf_auto: OnceLock<Arc<CfAuto>>,
    /// Сессии трекеров (`Data/cookie`) для `/stats/parsers`: те же, что у `Fetcher`.
    sessions: OnceLock<Arc<SessionStore>>,
    /// Правила сторожа вместо `limits_for_op` (`jobLimits` в Go, для тестов).
    job_limits: OnceLock<Box<JobLimitsFn>>,
    /// Встроенный планировщик: его счётчики показывает `/admin/scheduler`.
    scheduler: OnceLock<Arc<scheduler::Scheduler>>,
    /// Фоновые задачи сервера (`Background`): остановка их дожидается.
    background: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Сервер останавливается: пересчёт `stats.json` бросается.
    stopping: AtomicBool,
}

/// Запрос после разбора: путь раскодирован (`r.URL.Path` в Go).
pub struct Request {
    pub method: Method,
    /// Путь из строки запроса как есть, с `%`-кодами (из него `ServeMux`
    /// получает `EscapedPath`).
    pub raw_path: String,
    pub path: String,
    pub raw_query: String,
    pub headers: HeaderMap,
    pub host: String,
    pub remote: Option<IpAddr>,
    pub tls: bool,
    /// Тело запроса: его читают только обработчики `/admin/*` (не больше
    /// [`MAX_BODY`]).
    pub body: Vec<u8>,
    /// Идентификатор фильма в запросе; заполняет `Server::search_route`.
    id: idsearch::IdQuery,
}

/// Сколько тела читается: 16 МиБ архива (`/admin/backup/restore`) и запас на
/// обёртку `multipart`.
pub const MAX_BODY: usize = (16 << 20) + (64 << 10);

impl Request {
    /// Запрос из цели вида `http://host/path?query` или `/path?query` — для тестов
    /// и для разбора без axum. Негодный `%`-код в пути — `None`.
    pub fn from_target(
        method: Method,
        target: &str,
        headers: HeaderMap,
        remote: Option<IpAddr>,
    ) -> Option<Request> {
        let (host, rest) = match target.split_once("://") {
            Some((_, after)) => {
                let i = after.find('/').unwrap_or(after.len());
                (after[..i].to_string(), &after[i..])
            }
            None => (String::new(), target),
        };
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let host = headers
            .get(axum::http::header::HOST)
            .map(|h| String::from_utf8_lossy(h.as_bytes()).into_owned())
            .unwrap_or(host);
        let path = if path.is_empty() { "/" } else { path };
        Some(Request {
            method,
            raw_path: path.to_string(),
            path: decode_path(path)?,
            raw_query: query.to_string(),
            headers,
            host,
            remote,
            tls: false,
            body: Vec::new(),
            id: Default::default(),
        })
    }

    /// Тот же запрос с телом.
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Request {
        self.body = body.into();
        self
    }

    pub fn query(&self) -> Values {
        gourl::parse_query(&self.raw_query)
    }

    /// `Header.Get`: первое значение, без него — "".
    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default()
    }
}

/// Ответ: код, заголовки, тело.
pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Response {
        self.set_header(name, value);
        self
    }

    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn remove_header(&mut self, name: &str) {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    }

    pub fn set_header(&mut self, name: &'static str, value: impl Into<String>) {
        let value = value.into();
        match self
            .headers
            .iter_mut()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            Some(h) => h.1 = value,
            None => self.headers.push((name, value)),
        }
    }

    /// `writeCanonicalJSON`.
    pub fn json(status: u16, v: &Value) -> Response {
        Response::json_bytes(status, gojson::canonical(v).into_bytes())
    }

    pub fn json_bytes(status: u16, body: Vec<u8>) -> Response {
        Response {
            status,
            headers: vec![("Content-Type", "application/json; charset=utf-8".into())],
            body,
        }
    }

    /// `writeJSON` (`json.NewEncoder`): с переводом строки в конце.
    pub fn json_line(status: u16, v: &Value) -> Response {
        Response::json_bytes(status, gojson::encoder_line(v).into_bytes())
    }

    pub fn plain(status: u16, text: &str) -> Response {
        Response {
            status,
            headers: vec![("Content-Type", "text/plain; charset=utf-8".into())],
            body: text.as_bytes().to_vec(),
        }
    }

    pub fn xml(status: u16, body: String) -> Response {
        Response {
            status,
            headers: vec![("Content-Type", "application/xml; charset=utf-8".into())],
            body: body.into_bytes(),
        }
    }

    /// `http.NotFound`.
    pub fn not_found() -> Response {
        Response::plain(404, "404 page not found\n")
            .with_header("X-Content-Type-Options", "nosniff")
    }

    /// `http.Error`.
    pub fn error(status: u16, text: &str) -> Response {
        Response::plain(status, &format!("{text}\n"))
            .with_header("X-Content-Type-Options", "nosniff")
    }
}

impl Server {
    pub fn new(
        config: Config,
        db: Arc<Db>,
        tracks: Arc<TracksDb>,
        version: VersionInfo,
    ) -> Arc<Server> {
        let runs = RunStore::new(db.data_dir());
        Arc::new(Server {
            config: RwLock::new(Arc::new(config)),
            db,
            tracks,
            version,
            cache: SearchCache::new(Duration::from_secs(5 * 60), 10_000, 64 << 20),
            kp: kpimdb::Resolver::new(),
            jsondb_save_work: AtomicBool::new(false),
            cron: OnceLock::new(),
            runs,
            build_time: GoTime::from_unix(
                GoTime::now().unix_nanos().div_euclid(1_000_000_000) as i64,
                0,
            ),
            wwwroot: OnceLock::new(),
            background: Mutex::new(Vec::new()),
            stopping: AtomicBool::new(false),
            work_dir: OnceLock::new(),
            cf_auto: OnceLock::new(),
            sessions: OnceLock::new(),
            job_limits: OnceLock::new(),
            scheduler: OnceLock::new(),
        })
    }

    /// Каталог, от которого считаются `init.yaml` и относительный
    /// `schedulerfile` (в Go — рабочий каталог процесса). По умолчанию `.`.
    pub fn set_work_dir(&self, dir: impl Into<PathBuf>) {
        let _ = self.work_dir.set(dir.into());
    }

    pub fn work_dir(&self) -> &Path {
        self.work_dir.get().map_or(Path::new("."), PathBuf::as_path)
    }

    /// `init.yaml`, который пишут `/admin/config` и восстановление из архива.
    pub(crate) fn config_path(&self) -> PathBuf {
        self.work_dir().join("init.yaml")
    }

    /// `schedulerFilePath`: путь, как он записан в конфиге (`crontab` по
    /// умолчанию), и он же на диске.
    pub fn scheduler_file(&self) -> (String, PathBuf) {
        let cfg = self.config();
        let shown = match cfg.scheduler_file.trim() {
            "" => "crontab".to_string(),
            p => p.to_string(),
        };
        let disk = self.work_dir().join(&shown);
        (shown, disk)
    }

    /// Свой адрес сервиса, который переводит `tt…`, `kp…` и `tmdb…` в названия
    /// (без `/` в конце), — для тестов.
    pub fn set_title_api(&self, url: impl Into<String>) {
        self.kp.set_api_url(url.into());
    }

    /// Реестр доменов за Cloudflare (`/admin/cf-domains`): тот же, что у `Fetcher`.
    pub fn set_cf_auto(&self, cf: Arc<CfAuto>) {
        let _ = self.cf_auto.set(cf);
    }

    pub(crate) fn cf_auto(&self) -> Option<&Arc<CfAuto>> {
        self.cf_auto.get()
    }

    /// Сессии трекеров для `/stats/parsers` (`DefaultSessionStore`). Без них —
    /// `Data/cookie` базы.
    pub fn set_sessions(&self, sessions: Arc<SessionStore>) {
        let _ = self.sessions.set(sessions);
    }

    pub(crate) fn sessions(&self) -> &Arc<SessionStore> {
        self.sessions
            .get_or_init(|| SessionStore::open(self.db.data_dir().join("cookie")))
    }

    /// Свои правила сторожа обходов вместо `limits_for_op` (`jobLimits`).
    pub fn set_job_limits(&self, f: impl Fn(&str) -> JobLimits + Send + Sync + 'static) {
        let _ = self.job_limits.set(Box::new(f));
    }

    /// `SetScheduler`: встроенный планировщик для счётчиков `/admin/scheduler`.
    pub fn set_scheduler(&self, s: Arc<scheduler::Scheduler>) {
        let _ = self.scheduler.set(s);
    }

    pub(crate) fn scheduler(&self) -> Option<&Arc<scheduler::Scheduler>> {
        self.scheduler.get()
    }

    fn job_limits_for(&self, op: &str) -> JobLimits {
        match self.job_limits.get() {
            Some(f) => f(op),
            None => jobs::limits_for_op(op),
        }
    }

    /// `WWWRoot`: файлы этого каталога главнее встроенных.
    pub fn set_wwwroot(&self, dir: impl Into<PathBuf>) {
        let _ = self.wwwroot.set(dir.into());
    }

    /// `Background`: задача в пуле блокирующих, которую дождётся `wait_background`.
    pub(crate) fn background(self: &Arc<Self>, f: impl FnOnce(&Server) + Send + 'static) {
        let s = self.clone();
        let task = tokio::task::spawn_blocking(move || f(&s));
        let mut tasks = self
            .background
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
    }

    /// Остановка: идущий пересчёт `stats.json` бросается, прежний файл остаётся.
    /// Go его дожидается, а на большой базе это минуты: systemd убивает процесс
    /// раньше, чем база записана.
    pub fn stop_background(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// `Wait`: дождаться фоновых задач (`/stats/refresh`).
    pub async fn wait_background(&self) {
        loop {
            let tasks = std::mem::take(
                &mut *self
                    .background
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            if tasks.is_empty() {
                return;
            }
            for t in tasks {
                let _ = t.await;
            }
        }
    }

    /// Подключает парсеры: с этого момента работают маршруты `/cron/*`.
    pub fn set_cron(&self, cron: Arc<Cron>) {
        let _ = self.cron.set(cron);
    }

    pub fn config(&self) -> Arc<Config> {
        self.config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `UpdateConfig`: новый конфиг серверу, базе, парсерам и клиенту; кэш
    /// ответов сбрасывается.
    pub fn update_config(&self, config: Config) {
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(config.clone());
        if let Some(cron) = self.cron.get() {
            cron.update_config(config.clone());
        }
        self.db.set_config(config);
        self.cache.invalidate();
    }

    /// axum-обработчик на все пути.
    pub fn router(self: Arc<Self>) -> axum::Router {
        axum::Router::new().fallback(serve).with_state(self)
    }

    /// Прослойка (`middleware`) и выбор обработчика.
    pub async fn handle(self: &Arc<Self>, mut req: Request) -> Response {
        req.path = ulov_filedb::gostr::to_lower(&req.path);
        let from_local = req.remote.is_some_and(is_local_or_private);
        let local_only = is_local_only_path(&req.path);
        let mut resp = self.guarded(req, from_local, local_only).await;
        resp.set_header("Access-Control-Allow-Origin", "*");
        resp.set_header(
            "Access-Control-Allow-Headers",
            "Content-Type, Authorization, X-Api-Key, x-api-key",
        );
        resp.set_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS");
        if from_local || !local_only {
            resp.set_header("Access-Control-Allow-Private-Network", "true");
        }
        resp
    }

    async fn guarded(
        self: &Arc<Self>,
        req: Request,
        from_local: bool,
        local_only: bool,
    ) -> Response {
        let options = req.method == Method::OPTIONS;
        let refuse = |status| Response::new(if options { 204 } else { status });
        if !from_local && local_only {
            return refuse(403);
        }
        let cfg = self.config();
        if from_local
            && !cfg.dev_key.is_empty()
            && local_only
            && !dev_key_matches(&req, &cfg.dev_key)
        {
            return refuse(401);
        }
        if !cfg.api_key.is_empty() && !is_path_whitelisted(&req.path) {
            let key = api_key_of(&req);
            if key.is_empty() || !constant_time_eq(&key, &cfg.api_key) {
                return refuse(401);
            }
        }
        if options {
            return Response::new(204);
        }
        self.dispatch(req).await
    }

    /// Маршруты (`Handler`): шаблон выбирает `mux::resolve`, как `ServeMux`.
    /// Шаблоны Go, обработчиков которых ещё нет, — 404.
    async fn dispatch(self: &Arc<Self>, req: Request) -> Response {
        let route = match mux::resolve(&req.raw_path, &req.path) {
            mux::Resolved::Route(r) => r,
            mux::Resolved::Redirect(to) => {
                let url = if req.raw_query.is_empty() {
                    to
                } else {
                    format!("{to}?{}", req.raw_query)
                };
                let (get, head) = (req.method == Method::GET, req.method == Method::HEAD);
                return mux::redirect_response(get, head, &url, 307);
            }
        };
        let page = |name: &'static str| move |s: &Server, r: &Request| s.serve_html_file(r, name);
        match route {
            mux::ROOT => {
                self.blocking(req, |s, r| {
                    if r.path == "/" {
                        s.serve_html_file(r, "index.html")
                    } else {
                        s.serve_maybe_static(r)
                    }
                })
                .await
            }
            "/stats" => self.blocking(req, page("stats.html")).await,
            "/settings" => self.blocking(req, page("settings.html")).await,
            "/trackers" => self.blocking(req, page("trackers.html")).await,
            "/schedule" => self.blocking(req, page("schedule.html")).await,
            "/opensearch.xml" => statics::opensearch(&req),
            "/health" => Response::json(200, &json!({"status": "OK"})),
            "/version" => Response::json(200, &self.version.to_json()),
            "/lastupdatedb" => self.blocking(req, |s, _| api::last_update_db(s)).await,
            "/api/v1.0/conf" => api::conf(self, &req),
            "/api/v1.0/torrents" => api::torrents(self, req).await,
            "/api/v1.0/qualitys" => self.blocking(req, api::qualitys).await,
            "/torznab/api" => self.search_route(req, torznab::handle).await,
            "/api/v1/indexer" | "/api/v1/indexer/" => {
                self.search_route(req, prowlarr::indexer).await
            }
            "/api/v1/search" => self.search_route(req, prowlarr::search).await,
            "/api/v2.0/indexers/" => self.search_route(req, api::jackett).await,
            "/jsondb/save" => self.blocking(req, |s, _| api::jsondb_save(s)).await,
            "/sync/conf" => sync::conf(),
            "/sync/fdb" => self.blocking(req, sync::fdb).await,
            "/sync/fdb/torrents" => self.blocking(req, sync::fdb_torrents).await,
            "/sync/torrents" => self.blocking(req, sync::torrents).await,
            "/sync/tracks" | "/sync/tracks/check" => sync::tracks(),
            "/stats/meta" => self.blocking(req, stats::meta).await,
            "/stats/trackers" | "/stats/trackers/" => self.blocking(req, stats::trackers).await,
            "/stats/torrents" => self.blocking(req, stats::torrents).await,
            "/stats/refresh" => stats::refresh(self, &req),
            "/stats/parsers" => self.blocking(req, parsers::stats_parsers).await,
            "/health/background-jobs" => parsers::background_jobs(&req),
            "/admin/config" => self.blocking(req, admin::config).await,
            "/admin/scheduler" => self.blocking(req, admin::scheduler).await,
            "/admin/cf-domains" => admin::cf_domains(self, &req),
            "/admin/backup" => self.blocking(req, backup::backup).await,
            "/admin/backup/restore" => self.blocking(req, backup::restore).await,
            "/dev/findcorrupt" => self.blocking(req, dev::find_corrupt).await,
            "/dev/restorebucket" => self.blocking(req, dev::restore_bucket).await,
            "/dev/updatesize" => self.blocking(req, dev::update_size).await,
            "/dev/updatesearchname" => self.blocking(req, dev::update_search_name).await,
            "/dev/removenullvalues" => self.blocking(req, dev::remove_null_values).await,
            "/dev/findduplicatekeys" => self.blocking(req, dev::find_duplicate_keys).await,
            "/dev/findemptysearchfields" => self.blocking(req, dev::find_empty_search_fields).await,
            "/dev/resetchecktime" => self.blocking(req, dev::reset_check_time).await,
            "/dev/updatedetails" => self.blocking(req, dev::update_details).await,
            "/dev/fixknabennames" => self.blocking(req, dev::fix_knaben_names).await,
            "/dev/fixbitrunames" => self.blocking(req, dev::fix_bitru_names).await,
            "/dev/removebucket" => self.blocking(req, dev::remove_bucket).await,
            "/dev/testfetch" => dev::test_fetch(self, &req).await,
            "/dev/fixemptysearchfields" => self.blocking(req, dev::fix_empty_search_fields).await,
            "/dev/migrateanilibertyurls" => self.blocking(req, dev::migrate_aniliberty_urls).await,
            "/dev/removeduplicateaniliberty" => {
                self.blocking(req, dev::remove_duplicate_aniliberty).await
            }
            "/dev/fixanimelayerduplicates" => {
                self.blocking(req, dev::fix_animelayer_duplicates).await
            }
            "/dev/fixkinozalurls" => self.blocking(req, dev::fix_kinozal_urls).await,
            "/dev/fixselezenurls" => self.blocking(req, dev::fix_selezen_urls).await,
            "/dev/migrateviruseprojecturls" => {
                self.blocking(req, dev::migrate_viruseproject_urls).await
            }
            mux::CRON => self.cron_route(req).await,
            _ => Response::not_found(),
        }
    }

    /// `/cron/<трекер>/<операция>`: обход идёт отдельной задачей, а обработчик
    /// ждёт её ответа. Если клиент отключится (cron дёргает маршруты через
    /// `curl`), axum уничтожит обработчик, но не задачу: обход доработает, и
    /// его итог попадёт в `tracker_runs.json`. В Go то же даёт сам net/http:
    /// он не прерывает обработчик при отключении клиента.
    ///
    /// Запуск трекера идёт под присмотром сторожа ([`ulov_cron::jobs`]): он
    /// виден в `/health/background-jobs`, а зависший обход прерывается (`abort`
    /// задачи). Тогда ответ — 500 `context canceled`, как у Go-шного парсера с
    /// отменённым контекстом, а в итог запуска пишется причина.
    async fn cron_route(self: &Arc<Self>, req: Request) -> Response {
        if req.path == "/cron/maintenance/parseallstatus" {
            return self.blocking(req, parsers::parse_all_status).await;
        }
        let Some(cron) = self.cron.get().cloned() else {
            return Response::not_found();
        };
        let rest = req.path.strip_prefix("/cron/").unwrap_or("");
        let Some((tracker, op)) = rest.split_once('/') else {
            return Response::not_found();
        };
        if op.contains('/') || !cron.has_route(tracker, op) {
            return Response::not_found();
        }
        if req.method != Method::GET {
            return Response::new(405);
        }
        let (tracker, op, query) = (tracker.to_string(), op.to_string(), req.query());
        let me = self.clone();
        let task = tokio::spawn(async move {
            let (started, clock) = (GoTime::now(), Instant::now());
            let name = ulov_cron::known_tracker(&tracker);
            let job = name
                .as_deref()
                .map(|n| jobs::start_job(n, &op, me.job_limits_for(&op)));
            let run = tokio::spawn({
                let (tracker, op) = (tracker.clone(), op.clone());
                async move { cron.run(&tracker, &op, &query).await }
            });
            if let Some(job) = &job {
                let abort = run.abort_handle();
                job.set_cancel(move || abort.abort());
            }
            let result = run.await;
            if let Some(job) = &job {
                job.finish();
            }
            let reply = match result {
                Ok(reply) => reply?,
                Err(e) if e.is_cancelled() => ulov_cron::Reply {
                    status: 500,
                    body: json!({"error": "context canceled", "status": "error"}),
                    raw: None,
                },
                Err(e) => std::panic::resume_unwind(e.into_panic()),
            };
            if let Some(name) = name {
                let mut run = TrackerRun::from_reply(
                    &name,
                    &op,
                    started,
                    clock.elapsed().as_secs_f64(),
                    reply.status,
                    &reply.body,
                );
                // Причина сторожа главнее того, что парсер успел сказать.
                let reason = job.as_ref().map_or("", |j| j.cancel_reason());
                if !reason.is_empty() {
                    run.status = "canceled".into();
                    run.error = format!("{name}: {op} stopped by the watchdog — {reason}");
                }
                me.runs.record(run);
            }
            Some(reply)
        });
        match task.await {
            Ok(Some(r)) => match r.raw {
                // Готовое тело: у Go в нём поля структуры не по алфавиту.
                Some(raw) => Response::json_bytes(r.status, raw.into_bytes()),
                None => Response::json_line(r.status, &r.body),
            },
            Ok(None) => Response::not_found(),
            Err(e) => {
                tracing::error!("panic in {}: {e}", req.path);
                Response::error(500, r#"{"error":"internal server error"}"#)
            }
        }
    }

    /// Обработчик поиска: идентификатор из запроса сначала переводится в названия.
    async fn search_route(
        self: &Arc<Self>,
        mut req: Request,
        f: impl FnOnce(&Server, &Request) -> Response + Send + 'static,
    ) -> Response {
        req.id = idsearch::resolve(self, &req).await;
        self.blocking(req, f).await
    }

    /// Обработчик с чтением базы — в пуле блокирующих задач. Паника в нём —
    /// 500, как у восстановления после паники в Go.
    async fn blocking(
        self: &Arc<Self>,
        req: Request,
        f: impl FnOnce(&Server, &Request) -> Response + Send + 'static,
    ) -> Response {
        let s = self.clone();
        match tokio::task::spawn_blocking(move || f(&s, &req)).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("panic in handler: {e}");
                Response::error(500, r#"{"error":"internal server error"}"#)
            }
        }
    }
}

async fn serve(
    State(server): State<Arc<Server>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    req: axum::extract::Request,
) -> axum::response::Response {
    let (parts, body) = req.into_parts();
    let Some(path) = decode_path(parts.uri.path()) else {
        return to_axum(Response::plain(400, "400 Bad Request"));
    };
    // Тело нужно только `/admin/*`; остальные обработчики его не читают.
    let body = if ulov_filedb::gostr::to_lower(&path).starts_with("/admin/") {
        read_body(body).await
    } else {
        Vec::new()
    };
    let host = parts
        .headers
        .get(axum::http::header::HOST)
        .map(|h| String::from_utf8_lossy(h.as_bytes()).into_owned())
        .or_else(|| parts.uri.authority().map(|a| a.to_string()))
        .unwrap_or_default();
    let req = Request {
        method: parts.method,
        raw_path: parts.uri.path().to_string(),
        path,
        raw_query: parts.uri.query().unwrap_or("").to_string(),
        headers: parts.headers,
        host,
        remote: Some(remote.ip().to_canonical()),
        tls: false,
        body,
        id: Default::default(),
    };
    to_axum(server.handle(req).await)
}

/// Тело запроса, не больше [`MAX_BODY`]; остальное не читается (как
/// `io.LimitReader`). Обрыв соединения — то, что успело прийти.
async fn read_body(body: Body) -> Vec<u8> {
    use futures_util::StreamExt;
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while out.len() < MAX_BODY {
        match stream.next().await {
            Some(Ok(chunk)) => out.extend_from_slice(&chunk),
            _ => break,
        }
    }
    out.truncate(MAX_BODY);
    out
}

fn to_axum(r: Response) -> axum::response::Response {
    let mut resp = axum::response::Response::new(Body::from(r.body));
    *resp.status_mut() =
        StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (name, value) in r.headers {
        if let Ok(v) = HeaderValue::from_str(&value) {
            resp.headers_mut().insert(name, v);
        }
    }
    resp
}

/// Путь запроса с раскодированными `%XX`. Негодный код — `None` (Go отвечает 400).
fn decode_path(raw: &str) -> Option<String> {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3)?;
            let s = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(s, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// `isLocalOrPrivate`: петля, частные сети и IPv6 `fe80:`.
fn is_local_or_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.segments()[0] == 0xfe80,
    }
}

/// `isLocalOnlyPath`: служебные пути — только из локальной сети.
fn is_local_only_path(path: &str) -> bool {
    path.starts_with("/cron/")
        || path == "/jsondb"
        || path.starts_with("/jsondb/")
        || path.starts_with("/dev/")
        || path.starts_with("/admin/")
        || path.starts_with("/debug/")
}

/// `isPathWhitelisted`: пути, открытые без apikey. **Отличие от Go:** открыты все
/// страницы и их файлы, а не только поиск, статистика и настройки: иначе с
/// `apikey` у страниц нет меню, а `/trackers` и `/schedule` не открываются совсем.
/// Данные эти страницы берут запросами, которым ключ нужен.
fn is_path_whitelisted(path: &str) -> bool {
    matches!(
        path,
        "/" | "/stats"
            | "/stats/"
            | "/settings"
            | "/settings/"
            | "/trackers"
            | "/trackers/"
            | "/schedule"
            | "/schedule/"
            | "/manifest.json"
            | "/opensearch.xml"
            | "/health"
            | "/version"
            | "/lastupdatedb"
            | "/api/v1.0/conf"
    ) || ["/sync/", "/assets/", "/img/"]
        .iter()
        .any(|p| path.starts_with(p))
}

/// `getAPIKey`: `?apikey=`, заголовок `X-Api-Key` или `Authorization: Bearer`.
fn api_key_of(req: &Request) -> String {
    let q = req.query().get("apikey");
    if !q.is_empty() {
        return q;
    }
    let h = req.header("X-Api-Key");
    if !h.trim().is_empty() {
        return h.trim().to_string();
    }
    let auth = req.header("Authorization");
    let auth = auth.trim();
    if auth.len() >= 7 && auth.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ") {
        return auth[7..].trim().to_string();
    }
    String::new()
}

/// `devKeyMatches`: заголовок `X-Dev-Key` или `?devkey=`.
fn dev_key_matches(req: &Request, key: &str) -> bool {
    let h = req.header("X-Dev-Key");
    if !h.trim().is_empty() {
        return constant_time_eq(h.trim(), key);
    }
    let q = req.query().get("devkey");
    !q.is_empty() && constant_time_eq(&q, key)
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// `absoluteURL`: адрес на хосте запроса с учётом заголовков прокси.
fn absolute_url(req: &Request, path: &str) -> String {
    let mut scheme = if req.tls { "https" } else { "http" }.to_string();
    let proto = req.header("X-Forwarded-Proto");
    if !proto.trim().is_empty() {
        scheme = proto.trim().split(',').next().unwrap_or("").to_string();
    }
    let mut host = req.host.clone();
    let fwd = req.header("X-Forwarded-Host");
    if !fwd.trim().is_empty() {
        host = fwd
            .trim()
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    format!("{scheme}://{host}{path}")
}

/// `firstQueryURL`: первое непустое после обрезки значение из перечисленных параметров.
fn first_query(q: &Values, keys: &[&str]) -> String {
    keys.iter()
        .map(|k| q.get(k).trim().to_string())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// `atoi`: `strconv.Atoi` после обрезки, ошибка — 0.
fn atoi(v: &str) -> i64 {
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

/// `parseOptionalInt`: нет параметра — `def`.
fn parse_optional_int(q: &Values, key: &str, def: i64) -> i64 {
    let v = q.get(key);
    if v.is_empty() { def } else { atoi(&v) }
}

/// `firstCategoryValue`: первый параметр, имя которого начинается с `category`.
/// В Go — случайный из таких; здесь — первый по имени.
fn first_category_value(q: &Values) -> String {
    q.keys()
        .into_iter()
        .find(|k| k.starts_with(b"category"))
        .and_then(|k| q.all(&String::from_utf8_lossy(k)).first().cloned())
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default()
}

/// `strconv.ParseBool` с отброшенной ошибкой.
fn parse_bool(v: &str) -> bool {
    matches!(v, "1" | "t" | "T" | "TRUE" | "true" | "True")
}

/// `xml.EscapeText`.
pub(crate) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            c if !is_xml_char(c) => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

fn is_xml_char(c: char) -> bool {
    matches!(c, '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_match_go() {
        assert_eq!(atoi(" 42 "), 42);
        assert_eq!(atoi("4x"), 0);
        assert_eq!(atoi("99999999999999999999"), i64::MAX);
        assert_eq!(
            xml_escape("a\"b'c&<>\t\u{1}\u{FFFE}"),
            "a&#34;b&#39;c&amp;&lt;&gt;&#x9;\u{FFFD}\u{FFFD}"
        );
        assert_eq!(decode_path("/a%20b%2F"), Some("/a b/".into()));
        assert_eq!(decode_path("/a%zz"), None);
        assert!(is_local_or_private("192.168.1.5".parse().unwrap()));
        assert!(is_local_or_private(
            "::ffff:10.0.0.1".parse::<IpAddr>().unwrap().to_canonical()
        ));
        assert!(!is_local_or_private("8.8.8.8".parse().unwrap()));
    }
}
