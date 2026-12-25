//! Сборщик (`core/fetcher.go`): обычный запрос или браузер — по `fetchmode` и
//! реестру автоопределения Cloudflare; повтор `cf_clearance` из сессии
//! браузера; решение челленджа; вход через браузер.
//!
//! Отличие от Go: один `Fetcher` на процесс. В jacred-go у каждого парсера
//! свой, и кэш сессий браузера у них раздельный, хотя отсрочки, замки доменов
//! и реестр Cloudflare общие. Здесь сессия, полученная одним парсером, видна
//! и другим на том же домене.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use ulov_config::{Config, TrackerSettings};

use crate::cfauto::CfAuto;
use crate::client::{Clients, FetchResult};
use crate::cookies::{
    caller_has_clearance, cookie_fingerprint, cookie_name_list, join_cookies, merge_cookies,
    parse_browser_cookies, strip_cf_managed,
};
use crate::error::{FetchError, go_duration};
use crate::flare::{Cookie, FlareBackend, V1Request};
use crate::headers::{DEFAULT_USER_AGENT, same_page};
use crate::proxy::FetchProfile;
use crate::sessions::{FlareSession, SessionStore};

/// После неудачи браузера домен 3 минуты не получает новых попыток.
const FAIL_COOLDOWN: Duration = Duration::from_secs(180);
/// Сессия браузера, которой не пользовались 5 минут, закрывается.
const SESSION_IDLE_TTL: Duration = Duration::from_secs(300);
const REAPER_INTERVAL: Duration = Duration::from_secs(60);
/// Ожидание после загрузки: долгое при холодном решении (анти-бот JS
/// nnmclub ставит куки через ~2 с), короткое, когда клиренс уже есть.
const SOLVE_WAIT: i64 = 8;
const RENDER_WAIT: i64 = 2;
/// Клиренс, отвергнутый в первые 2 минуты, для нашего клиента не годился
/// никогда, а не протух (настоящий срок — 30–120 минут).
const REPLAY_FRESH_WINDOW: Duration = Duration::from_secs(120);
/// Сколько помнить первый такой отказ в ожидании второго.
const REPLAY_STRIKE_WINDOW: Duration = Duration::from_secs(600);
/// Как часто осуждённый домен получает одну пробу повтора.
const REPLAY_RETRY_INTERVAL: Duration = Duration::from_secs(300);
/// Сколько верить отметке «домен недавно показывал челлендж».
const PROBE_TTL: Duration = Duration::from_secs(6 * 3600);
const REPLAY_HOSTILE_TTL: Duration = PROBE_TTL;
/// Одна сессия браузера на все трекеры.
pub const SHARED_SESSION: &str = "jacred-shared";
/// Сессию браузера (`cf_clearance`) используем не дольше часа.
const SESSION_TTL: Duration = Duration::from_secs(3600);
const DOMAIN_LOCK_TTL: Duration = Duration::from_secs(2 * 3600);
/// Пересоздавать службу браузера не чаще раза в 5 минут.
const RECYCLE_INTERVAL: Duration = Duration::from_secs(300);
const NON_CF_BLOCK_WINDOW: Duration = Duration::from_secs(3600);
/// Сколько браузерных операций идёт одновременно.
const MAX_SOLVES: usize = 2;

/// Параметры [`Fetcher::request`] (`FetchOptions`). Пустое — по умолчанию.
#[derive(Clone, Default)]
pub struct FetchOptions {
    /// `GET` по умолчанию.
    pub method: String,
    pub body: Vec<u8>,
    pub content_type: String,
    /// Сливается с `cookie` трекера.
    pub extra_cookie: String,
    pub user_agent: String,
    pub extra_headers: Vec<(String, String)>,
    /// Не следовать редиректам: вход получает сессию в `Set-Cookie` на 302.
    pub no_redirect: bool,
}

/// Результат входа через браузер.
pub struct BrowserLogin {
    pub cookies: String,
    pub user_agent: String,
    pub body: String,
    pub turnstile_token: String,
}

#[derive(Default)]
struct State {
    last_fail: HashMap<String, Instant>,
    replay_hostile: HashMap<String, Instant>,
    replay_strike: HashMap<String, Instant>,
    replay_probe: HashMap<String, Instant>,
    last_challenge: HashMap<String, Instant>,
    non_cf_seen: HashMap<String, Instant>,
}

struct DomainLock {
    mu: Arc<tokio::sync::Mutex<()>>,
    last_used: Instant,
}

#[derive(Default)]
struct DomainLocks {
    map: HashMap<String, DomainLock>,
    sweep: usize,
}

pub struct Fetcher {
    cfg: RwLock<Arc<Config>>,
    clients: Clients,
    flare: Arc<dyn FlareBackend>,
    sessions: Arc<SessionStore>,
    cf_auto: Arc<CfAuto>,
    cache: RwLock<HashMap<String, FlareSession>>,
    state: Mutex<State>,
    browser_cookies: Mutex<HashMap<String, String>>,
    locks: Mutex<DomainLocks>,
    solve_sem: Arc<Semaphore>,
    serial_sem: Arc<Semaphore>,
    shutdown: AtomicBool,
    inflight: AtomicUsize,
    inflight_done: Notify,
    last_used: Mutex<HashMap<String, Instant>>,
    last_recycle: Mutex<Option<Instant>>,
    reaper: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct Slot {
    _serial: Option<OwnedSemaphorePermit>,
    _main: OwnedSemaphorePermit,
}

/// Браузерная операция в работе: остановка ждёт, пока их не останется.
struct Inflight<'a>(&'a Fetcher);

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        if self.0.inflight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.inflight_done.notify_waiters();
        }
    }
}

fn elapsed(t: &Instant) -> Duration {
    t.elapsed()
}

impl Fetcher {
    /// Сборщик с хранилищем кук в `<data>/cookie` и реестром Cloudflare в
    /// `<data>/temp/cf_auto.json`. Сессии браузера, сохранённые на диске и
    /// ещё не протухшие, подхватываются, чтобы перезапуск не стоил решения
    /// челленджа на каждом трекере.
    pub fn new(cfg: Config, data_dir: &Path, flare: Arc<dyn FlareBackend>) -> Arc<Fetcher> {
        let sessions = SessionStore::open(data_dir.join("cookie"));
        let _ = std::fs::create_dir_all(data_dir.join("temp"));
        let cf_auto = CfAuto::open(Some(data_dir.join("temp").join("cf_auto.json")));
        let cache = sessions.flare_sessions(SESSION_TTL);
        Arc::new(Fetcher {
            cfg: RwLock::new(Arc::new(cfg)),
            clients: Clients::default(),
            flare,
            sessions,
            cf_auto,
            cache: RwLock::new(cache),
            state: Mutex::new(State::default()),
            browser_cookies: Mutex::new(HashMap::new()),
            locks: Mutex::new(DomainLocks::default()),
            solve_sem: Arc::new(Semaphore::new(MAX_SOLVES)),
            serial_sem: Arc::new(Semaphore::new(1)),
            shutdown: AtomicBool::new(false),
            inflight: AtomicUsize::new(0),
            inflight_done: Notify::new(),
            last_used: Mutex::new(HashMap::new()),
            last_recycle: Mutex::new(None),
            reaper: Mutex::new(None),
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.read().unwrap().clone()
    }

    pub fn update_config(&self, cfg: Config) {
        *self.cfg.write().unwrap() = Arc::new(cfg);
    }

    /// Куки входа парсеров (`Data/cookie`).
    pub fn sessions(&self) -> &Arc<SessionStore> {
        &self.sessions
    }

    /// Реестр автоопределения Cloudflare (для `/admin/cf-domains`).
    pub fn cf_auto(&self) -> &Arc<CfAuto> {
        &self.cf_auto
    }

    /// Запускает закрытие сессий браузера, простаивающих дольше 5 минут.
    pub fn start(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(REAPER_INTERVAL);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(f) = me.upgrade() else { return };
                if f.shutdown.load(Ordering::SeqCst) {
                    return;
                }
                f.reap_idle_sessions().await;
            }
        });
        *self.reaper.lock().unwrap() = Some(task);
    }

    async fn reap_idle_sessions(&self) {
        let idle: Vec<String> = {
            let mut used = self.last_used.lock().unwrap();
            let idle: Vec<String> = used
                .iter()
                .filter(|(_, t)| elapsed(t) > SESSION_IDLE_TTL)
                .map(|(k, _)| k.clone())
                .collect();
            for k in &idle {
                used.remove(k);
            }
            idle
        };
        for session in idle {
            let req = V1Request {
                cmd: "sessions.destroy".into(),
                session: session.clone(),
                ..V1Request::default()
            };
            if self
                .flare
                .request(req, Duration::from_secs(10))
                .await
                .status
                == "ok"
            {
                tracing::info!("flaresolverr: reaped idle session {session}");
            }
        }
    }

    /// Остановка: новые браузерные операции отклоняются, идущие получают до
    /// 10 с, затем служба закрывается, а куки и реестр пишутся на диск.
    pub async fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(task) = self.reaper.lock().unwrap().take() {
            task.abort();
        }
        let wait = async {
            loop {
                let notified = self.inflight_done.notified();
                if self.inflight.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .is_err()
        {
            tracing::warn!(
                "flaresolverr: shutdown timeout, {} solves still in flight",
                self.inflight.load(Ordering::SeqCst)
            );
        }
        self.flare.close().await;
        self.sessions.flush();
        self.cf_auto.flush();
    }

    // ------------------------------------------------------------------ запросы

    /// `Get`: GET по `fetchmode` трекера.
    pub async fn get(
        &self,
        raw_url: &str,
        tracker: &TrackerSettings,
    ) -> Result<FetchResult, FetchError> {
        self.get_ext(raw_url, tracker, "", "").await
    }

    /// `GetExt`: GET с дополнительной кукой (её даёт вход парсера) и своим
    /// User-Agent для обычного запроса. Через браузер User-Agent всегда его:
    /// кука привязана к UA, с которым решён челлендж.
    pub async fn get_ext(
        &self,
        raw_url: &str,
        tracker: &TrackerSettings,
        extra_cookie: &str,
        user_agent: &str,
    ) -> Result<FetchResult, FetchError> {
        let cookie = tracker_cookie(tracker, extra_cookie);
        let domain = extract_domain(raw_url);
        let flare_mode = self.flare_mode(tracker, &domain);
        let cookie = cookie.trim();
        let profile = FetchProfile::for_url(
            raw_url,
            tracker.use_proxy,
            tracker.insecure_skip_verify,
            &self.config(),
        );
        if flare_mode {
            return self.fetch_via_flare(raw_url, cookie, &[], &profile).await;
        }
        let ua = if user_agent.trim().is_empty() {
            DEFAULT_USER_AGENT
        } else {
            user_agent
        };
        let res = self
            .clients
            .send("GET", raw_url, cookie, ua, "", None, &[], &profile)
            .await?;
        // Обычный запрос получил челлендж: домен отмечается, и тот же запрос
        // идёт через браузер; следующие сразу пойдут туда.
        if is_cloudflare_challenge(&res.body) {
            self.cf_auto.mark(&domain);
            return self.fetch_via_flare(raw_url, cookie, &[], &profile).await;
        }
        self.note_non_cf_block(&domain, raw_url, res.status);
        Ok(res)
    }

    /// `Do`: запрос с методом, телом и заголовками.
    ///
    /// - GET через браузер идёт тем же путём, что [`Fetcher::get`].
    /// - Не-GET через браузер: куки и UA берутся из сессии браузера (если её
    ///   нет — решается челлендж), а сам запрос уходит обычным клиентом.
    pub async fn request(
        &self,
        raw_url: &str,
        tracker: &TrackerSettings,
        opts: FetchOptions,
    ) -> Result<FetchResult, FetchError> {
        let method = match opts.method.trim().to_ascii_uppercase() {
            m if m.is_empty() => "GET".to_string(),
            m => m,
        };
        let mut cookie = tracker_cookie(tracker, &opts.extra_cookie)
            .trim()
            .to_string();
        let domain = extract_domain(raw_url);
        let flare_mode = self.flare_mode(tracker, &domain);
        let mut profile = FetchProfile::for_url(
            raw_url,
            tracker.use_proxy,
            tracker.insecure_skip_verify,
            &self.config(),
        );
        profile.no_redirect = opts.no_redirect;

        if flare_mode && method == "GET" {
            return self
                .fetch_via_flare(raw_url, &cookie, &opts.extra_headers, &profile)
                .await;
        }
        let mut ua = opts.user_agent.clone();
        if flare_mode {
            let (flare_cookie, flare_ua) = self.get_flare_cookies(raw_url).await;
            if !flare_cookie.is_empty() {
                // Сессия входа вызывающего главнее гостевой сессии браузера.
                cookie = merge_cookies(&flare_cookie, &cookie);
            }
            if ua.trim().is_empty() && !flare_ua.is_empty() {
                ua = flare_ua;
            }
        }
        if ua.trim().is_empty() {
            ua = DEFAULT_USER_AGENT.to_string();
        }
        let body = Some(opts.body.as_slice());
        let res = self
            .clients
            .send(
                &method,
                raw_url,
                &cookie,
                &ua,
                &opts.content_type,
                body,
                &opts.extra_headers,
                &profile,
            )
            .await?;
        // Челлендж на обычный запрос. Повторить POST безопасно: Cloudflare
        // отказывает раньше, чем запрос доходит до сайта.
        if !flare_mode && is_cloudflare_challenge(&res.body) {
            self.cf_auto.mark(&domain);
            if method == "GET" {
                return self
                    .fetch_via_flare(raw_url, &cookie, &opts.extra_headers, &profile)
                    .await;
            }
            let (flare_cookie, flare_ua) = self.get_flare_cookies(raw_url).await;
            if !flare_cookie.is_empty() {
                cookie = merge_cookies(&flare_cookie, &cookie);
            }
            let mut retry_ua = opts.user_agent.clone();
            if retry_ua.trim().is_empty() {
                retry_ua = flare_ua;
            }
            if retry_ua.trim().is_empty() {
                retry_ua = DEFAULT_USER_AGENT.to_string();
            }
            return self
                .clients
                .send(
                    &method,
                    raw_url,
                    &cookie,
                    &retry_ua,
                    &opts.content_type,
                    body,
                    &opts.extra_headers,
                    &profile,
                )
                .await;
        }
        if !flare_mode {
            self.note_non_cf_block(&domain, raw_url, res.status);
        }
        Ok(res)
    }

    fn flare_mode(&self, tracker: &TrackerSettings, domain: &str) -> bool {
        tracker
            .fetch_mode
            .trim()
            .eq_ignore_ascii_case("flaresolverr")
            || self.cf_auto.is_cf(domain)
    }

    /// `GetFlareCookies`: куки и UA сессии браузера; нет сессии — решается челлендж.
    pub async fn get_flare_cookies(&self, raw_url: &str) -> (String, String) {
        let domain = extract_domain(raw_url);
        if let Some(s) = self.get_flare_session(&domain) {
            return (s.cookies, s.user_agent);
        }
        match self.solve_flare(raw_url, &domain, "", false, false).await {
            Ok((s, _)) => (s.cookies, s.user_agent),
            Err(_) => (String::new(), String::new()),
        }
    }

    /// `PeekFlareCookies`: куки и UA сессии браузера без решения челленджа.
    pub fn peek_flare_cookies(&self, raw_url: &str) -> Option<(String, String)> {
        self.get_flare_session(&extract_domain(raw_url))
            .map(|s| (s.cookies, s.user_agent))
    }

    /// `InvalidateSession`: забыть сессию браузера домена.
    pub fn invalidate_session(&self, raw_url: &str) {
        let domain = extract_domain(raw_url);
        self.clear_flare_session(&domain);
        tracing::info!("flaresolverr: session invalidated for {domain}");
    }

    /// `FlareCooldown`: сколько ещё домен адреса в отсрочке после неудачи браузера.
    pub fn flare_cooldown(&self, raw_url: &str) -> Option<Duration> {
        self.cooldown_remaining(&extract_domain(raw_url))
    }

    /// `fetchViaFlare`:
    /// 1. есть сессия браузера — повторить её куки обычным клиентом;
    /// 2. сессии нет и челлендж давно не видели — пробный обычный запрос
    ///    (сайт мог снять Cloudflare);
    /// 3. браузер открывает страницу; его ответ и есть результат, если он на
    ///    той странице, что просили;
    /// 4. иначе — повтор с новыми куками, а при отказе — ответ браузера.
    async fn fetch_via_flare(
        &self,
        raw_url: &str,
        cookie: &str,
        extra: &[(String, String)],
        profile: &FetchProfile,
    ) -> Result<FetchResult, FetchError> {
        let domain = extract_domain(raw_url);
        let mut force_render = false;
        let mut session_was_valid = false;

        if let Some(sess) = self.get_flare_session(&domain) {
            if self.skip_replay(&domain) {
                // Повтор здесь заведомо не проходит: сразу в браузер, у которого
                // клиренс уже есть, — это отрисовка, а не новое решение.
                session_was_valid = true;
                force_render = true;
            } else {
                let res = self
                    .fetch_with_cookies(raw_url, cookie, &sess, extra, profile)
                    .await;
                if let Ok(r) = &res
                    && r.status != 403
                    && !is_cloudflare_challenge(&r.body)
                {
                    if self.replay_hostile(&domain) {
                        tracing::info!(
                            "flaresolverr: {domain} replay works again — back off the browser"
                        );
                    }
                    self.clear_replay_hostile(&domain);
                    return res;
                }
                let challenged = res.as_ref().is_ok_and(|r| is_cloudflare_challenge(&r.body));
                let age = sess.obtained.elapsed().unwrap_or_default();
                // Порядок веток важен: вызов отклонённого домена — это проба,
                // а не протухшие куки; сброс сессии стоил бы холодного решения.
                if challenged && age < REPLAY_FRESH_WINDOW {
                    session_was_valid = true;
                    let was_hostile = self.replay_hostile(&domain);
                    if self.mark_replay_hostile(&domain) {
                        tracing::warn!(
                            "flaresolverr: {domain} challenged a freshly issued clearance twice — replay is unusable here, routing this domain through the browser"
                        );
                    } else if was_hostile {
                        tracing::info!(
                            "flaresolverr: {domain} replay probe still challenged — staying on the browser, next probe in {}",
                            go_duration(REPLAY_RETRY_INTERVAL)
                        );
                    } else {
                        tracing::info!(
                            "flaresolverr: {domain} challenged a clearance issued {} ago — rendering this page in the browser, but keeping the replay for the next one",
                            go_duration(age)
                        );
                    }
                } else if challenged && self.replay_hostile(&domain) {
                    session_was_valid = true;
                    tracing::info!(
                        "flaresolverr: {domain} replay probe still challenged (age={}) — keeping the session, staying on the browser",
                        go_duration(age)
                    );
                } else if challenged {
                    self.clear_flare_session(&domain);
                    let status = res.as_ref().map(|r| r.status).unwrap_or(0);
                    tracing::info!(
                        "flaresolverr: {domain} cookie replay got a challenge (status={status}, age={}) — cookies stale, re-solving",
                        go_duration(age)
                    );
                } else {
                    session_was_valid = true;
                    match &res {
                        Err(e) => tracing::info!(
                            "flaresolverr: {domain} cookie replay failed ({e}) — falling back to the browser"
                        ),
                        Ok(r) => tracing::info!(
                            "flaresolverr: {domain} cookie replay rejected (status={}, no challenge markers) — cookies kept, rendering in the browser",
                            r.status
                        ),
                    }
                }
                force_render = true;
            }
        } else if !self.recent_challenge_seen(&domain)
            && let Ok(probe) = self
                .clients
                .send(
                    "GET",
                    raw_url,
                    cookie,
                    DEFAULT_USER_AGENT,
                    "",
                    None,
                    extra,
                    profile,
                )
                .await
        {
            if probe.status != 403 && !is_cloudflare_challenge(&probe.body) {
                self.clear_challenge_seen(&domain);
                return Ok(probe);
            }
            self.mark_challenge_seen(&domain);
        }

        let (sess, direct) = match self
            .solve_flare(raw_url, &domain, cookie, force_render, session_was_valid)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                // Без обычного запроса взамен: сайт за Cloudflare, ответом будет
                // челлендж. 503 — чтобы сработали повторы парсера.
                tracing::warn!("flaresolverr: solve failed for {domain}: {e}");
                return Ok(FetchResult {
                    body: Vec::new(),
                    status: 503,
                    headers: None,
                });
            }
        };
        if let Some(d) = &direct
            && !is_cloudflare_challenge(&d.body)
        {
            return Ok(direct.unwrap());
        }
        let res = self
            .fetch_with_cookies(raw_url, cookie, &sess, extra, profile)
            .await;
        if let Ok(r) = &res
            && r.status != 403
            && !is_cloudflare_challenge(&r.body)
        {
            return res;
        }
        match direct {
            Some(d) => Ok(d),
            None => res,
        }
    }

    /// `fetchWithCookies`: обычный запрос с куками и UA сессии браузера.
    ///
    /// Куки входа вызывающего главнее гостевых кук браузера, но только куки
    /// входа: `cf_clearance`, сохранённая вместе с ними при входе, сессию не
    /// перебивает (иначе часовой давности клиренс затирал только что
    /// полученный). Если клиренс сессии отвергнут, а у вызывающего есть свой —
    /// ещё одна попытка только с кукой вызывающего: на rutracker именно она
    /// повторялась, когда клиренс из браузера — нет.
    async fn fetch_with_cookies(
        &self,
        raw_url: &str,
        cookie: &str,
        sess: &FlareSession,
        extra: &[(String, String)],
        profile: &FetchProfile,
    ) -> Result<FetchResult, FetchError> {
        let merged = merge_cookies(&sess.cookies, &strip_cf_managed(cookie));
        let ua = if sess.user_agent.is_empty() {
            DEFAULT_USER_AGENT
        } else {
            &sess.user_agent
        };
        let res = self
            .clients
            .send("GET", raw_url, &merged, ua, "", None, extra, profile)
            .await;
        let Ok(first) = &res else { return res };
        if !caller_has_clearance(cookie)
            || (first.status != 403 && !is_cloudflare_challenge(&first.body))
        {
            return res;
        }
        match self
            .clients
            .send(
                "GET",
                raw_url,
                cookie,
                DEFAULT_USER_AGENT,
                "",
                None,
                extra,
                profile,
            )
            .await
        {
            Ok(retry) if retry.status != 403 && !is_cloudflare_challenge(&retry.body) => {
                tracing::info!(
                    "flaresolverr: {} replayed with the caller's own clearance after the session's was challenged",
                    extract_domain(raw_url)
                );
                Ok(retry)
            }
            _ => res,
        }
    }

    /// `solveFlare`: браузер открывает адрес (для файла — корень сайта).
    /// Возвращает сессию и, если браузер оказался на той же странице, её тело.
    ///
    /// `force_render` — открыть страницу, даже если сессия есть: её куки для
    /// этого адреса уже не сработали. `have_clearance` — клиренс у браузера
    /// уже есть, это отрисовка (короткое ожидание), а не холодное решение.
    async fn solve_flare(
        &self,
        raw_url: &str,
        domain: &str,
        cookie: &str,
        force_render: bool,
        have_clearance: bool,
    ) -> Result<(FlareSession, Option<FetchResult>), FetchError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(FetchError::ShuttingDown);
        }
        if let Some(remaining) = self.cooldown_remaining(domain) {
            return Err(FetchError::Cooldown {
                domain: domain.to_string(),
                remaining,
            });
        }
        let lock = self.domain_lock(domain);
        let _guard = lock.lock().await;
        // Пока ждали замок, домен мог решить другой вызов.
        if !force_render && let Some(s) = self.get_flare_session(domain) {
            return Ok((s, None));
        }
        // ...или провалиться: тогда не запускаем браузер ещё раз.
        if let Some(remaining) = self.cooldown_remaining(domain) {
            return Err(FetchError::Cooldown {
                domain: domain.to_string(),
                remaining,
            });
        }
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(FetchError::ShuttingDown);
        }
        let _slot = self.acquire_slot().await;
        let _inflight = self.begin_inflight();

        if have_clearance {
            tracing::info!(
                "flaresolverr: rendering {domain} in the browser (clearance already held)"
            );
        } else {
            tracing::info!("flaresolverr: solving challenge for {domain}");
        }
        // Файл браузер не отрисует, а будет ждать сохранения; клиренс выдаётся
        // на домен, так что корня сайта достаточно.
        let (solve_url, redirected) = if looks_like_binary_download(raw_url) {
            (origin_url(raw_url), true)
        } else {
            (raw_url.to_string(), false)
        };
        // Сессия входа вызывающего — браузеру, иначе он видит сайт гостем.
        let send = self.cookies_for_browser(domain, cookie);
        if !send.is_empty() {
            tracing::info!(
                "flaresolverr: handing {domain} session to the browser [{}]",
                cookie_name_list(&send)
            );
        }
        let resp = self
            .flare
            .request(
                V1Request {
                    cmd: "request.get".into(),
                    url: solve_url.clone(),
                    max_timeout: 90000,
                    wait_in_seconds: if have_clearance {
                        RENDER_WAIT
                    } else {
                        SOLVE_WAIT
                    },
                    session: SHARED_SESSION.into(),
                    session_ttl_minutes: SESSION_TTL.as_secs() as i64 / 60,
                    cookies: send,
                    ..V1Request::default()
                },
                Duration::from_secs(110),
            )
            .await;
        self.mark_session_used(SHARED_SESSION);
        if resp.status != "ok" {
            self.mark_failure(domain);
            self.note_cold_solve_failure(domain, have_clearance).await;
            return Err(FetchError::Flare(format!(
                "flaresolverr status={} message={}",
                resp.status, resp.message
            )));
        }
        let Some(sol) = resp.solution else {
            self.mark_failure(domain);
            self.note_cold_solve_failure(domain, have_clearance).await;
            return Err(FetchError::Flare(
                "flaresolverr: no solution returned".into(),
            ));
        };
        self.clear_failure(domain);

        let cookie_str = join_cookies(&sol.cookies);
        let has_clearance = sol.cookies.iter().any(|c| c.name == "cf_clearance");
        tracing::info!(
            "flaresolverr: solved {domain} cookies={} [{}] clearance={has_clearance}",
            sol.cookies.len(),
            cookie_name_list(&sol.cookies)
        );
        let sess = FlareSession {
            cookies: cookie_str,
            user_agent: if sol.user_agent.is_empty() {
                DEFAULT_USER_AGENT.into()
            } else {
                sol.user_agent.clone()
            },
            browser_id: SHARED_SESSION.into(),
            obtained: SystemTime::now(),
        };
        // Пустой набор кук — не отказ браузера: Cloudflare не выдал клиренс,
        // страница отрисована, и этот домен открывается только браузером.
        // Отсрочка здесь стоила kinozal целого дня 503.
        if sess.cookies.is_empty() {
            tracing::info!(
                "flaresolverr: {domain} issued no cookies — browser-only for this page, not caching a session"
            );
        } else {
            self.cache
                .write()
                .unwrap()
                .insert(domain.to_string(), sess.clone());
            self.sessions.save_flare(domain, &sess);
        }
        // Тело браузера годится, только если он на той странице, что просили:
        // rutracker отправляет холодный профиль на главную форума.
        let mut direct = None;
        if !redirected && !sol.response.is_empty() && same_page(&sol.url, &solve_url) {
            direct = Some(FetchResult {
                body: sol.response.into_bytes(),
                status: if sol.status == 0 {
                    200
                } else {
                    sol.status as u16
                },
                headers: None,
            });
        } else if !redirected && !sol.url.is_empty() && !same_page(&sol.url, &solve_url) {
            tracing::info!(
                "flaresolverr: {domain} redirected the browser to {} — refetching {solve_url} over HTTP",
                sol.url
            );
        }
        Ok((sess, direct))
    }

    /// `PostViaBrowser`: отправить форму браузером; куки, которые поставил
    /// сайт, и тело ответа. Для входа, поэтому отсрочка браузера не
    /// проверяется: вход — один запрос и ворота всего обхода, а отсрочку мог
    /// открыть сбой отрисовки другой страницы. Неудача домен всё же отмечает.
    pub async fn post_via_browser(
        &self,
        raw_url: &str,
        post_data: &str,
        cookie: &str,
    ) -> Result<(String, String), FetchError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(FetchError::ShuttingDown);
        }
        let domain = extract_domain(raw_url);
        let lock = self.domain_lock(&domain);
        let _guard = lock.lock().await;
        let _slot = self.acquire_slot().await;
        let _inflight = self.begin_inflight();
        tracing::info!("flaresolverr: submitting a form to {domain} in the browser");
        let resp = self
            .flare
            .request(
                V1Request {
                    cmd: "request.post".into(),
                    url: raw_url.into(),
                    post_data: post_data.into(),
                    max_timeout: 90000,
                    wait_in_seconds: SOLVE_WAIT,
                    session: SHARED_SESSION.into(),
                    session_ttl_minutes: SESSION_TTL.as_secs() as i64 / 60,
                    cookies: self.cookies_for_browser(&domain, cookie),
                    ..V1Request::default()
                },
                Duration::from_secs(120),
            )
            .await;
        self.mark_session_used(SHARED_SESSION);
        let sol = self.solution_or_fail(&domain, resp)?;
        tracing::info!(
            "flaresolverr: form submitted to {domain}, cookies={} [{}]",
            sol.cookies.len(),
            cookie_name_list(&sol.cookies)
        );
        // Браузер теперь держит то, что поставил сайт.
        self.forget_browser_cookies(&domain);
        Ok((join_cookies(&sol.cookies), sol.response))
    }

    /// `SolveForLogin`: браузер открывает страницу входа; все его куки, UA,
    /// тело и токен Turnstile, если виджет на странице. Отсрочку не
    /// проверяет — см. [`Fetcher::post_via_browser`].
    pub async fn solve_for_login(&self, raw_url: &str) -> Result<BrowserLogin, FetchError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(FetchError::ShuttingDown);
        }
        let domain = extract_domain(raw_url);
        let lock = self.domain_lock(&domain);
        let _guard = lock.lock().await;
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(FetchError::ShuttingDown);
        }
        let _slot = self.acquire_slot().await;
        let _inflight = self.begin_inflight();
        tracing::info!("flaresolverr: solving login flow for {domain}");
        let resp = self
            .flare
            .request(
                V1Request {
                    cmd: "request.get".into(),
                    url: raw_url.into(),
                    max_timeout: 90000,
                    wait_in_seconds: 12,
                    session: SHARED_SESSION.into(),
                    session_ttl_minutes: SESSION_TTL.as_secs() as i64 / 60,
                    tabs_till_verify: Some(1),
                    ..V1Request::default()
                },
                Duration::from_secs(120),
            )
            .await;
        self.mark_session_used(SHARED_SESSION);
        let sol = self.solution_or_fail(&domain, resp)?;
        let cookies = join_cookies(&sol.cookies);
        let user_agent = if sol.user_agent.is_empty() {
            DEFAULT_USER_AGENT.to_string()
        } else {
            sol.user_agent
        };
        tracing::info!(
            "flaresolverr: login solve {domain} cookies={} body={} turnstile={}",
            sol.cookies.len(),
            sol.response.len(),
            !sol.turnstile_token.is_empty()
        );
        if !cookies.is_empty() {
            self.clear_failure(&domain);
            self.remember_session(&domain, &cookies, &user_agent);
        }
        Ok(BrowserLogin {
            cookies,
            user_agent,
            body: sol.response,
            turnstile_token: sol.turnstile_token,
        })
    }

    /// `LoginViaFlare`: браузер отправляет форму входа, решив челлендж, если он
    /// есть; все куки ответа идут и вызывающему, и в сессию домена. Отсрочку не
    /// проверяет — см. [`Fetcher::post_via_browser`].
    pub async fn login_via_flare(
        &self,
        raw_url: &str,
        post_data: &str,
    ) -> Result<BrowserLogin, FetchError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(FetchError::ShuttingDown);
        }
        let domain = extract_domain(raw_url);
        let lock = self.domain_lock(&domain);
        let _guard = lock.lock().await;
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(FetchError::ShuttingDown);
        }
        let _slot = self.acquire_slot().await;
        let _inflight = self.begin_inflight();
        tracing::info!("flaresolverr: submitting login POST for {domain}");
        let ttl = SESSION_TTL.as_secs() as i64 / 60;
        let resp = self
            .flare
            .request(
                V1Request {
                    cmd: "request.post".into(),
                    url: raw_url.into(),
                    post_data: post_data.into(),
                    max_timeout: 90000,
                    wait_in_seconds: 3,
                    session: SHARED_SESSION.into(),
                    session_ttl_minutes: ttl,
                    ..V1Request::default()
                },
                Duration::from_secs(120),
            )
            .await;
        self.mark_session_used(SHARED_SESSION);
        let sol = self.solution_or_fail(&domain, resp)?;
        let mut cookies = join_cookies(&sol.cookies);
        let mut user_agent = if sol.user_agent.is_empty() {
            DEFAULT_USER_AGENT.to_string()
        } else {
            sol.user_agent
        };
        let mut body = sol.response;
        tracing::info!(
            "flaresolverr: login POST {domain} returned cookies={} body={}",
            sol.cookies.len(),
            body.len()
        );
        // Обход ошибки flaresolverr-go: после отправки формы куки читаются
        // раньше, чем страница устоялась. В сессии они есть — перечитываем
        // их, открыв корень сайта.
        if cookies.is_empty() {
            let origin = origin_url(raw_url);
            tracing::info!("flaresolverr: post returned 0 cookies, probing {origin} for auth jar");
            let resp2 = self
                .flare
                .request(
                    V1Request {
                        cmd: "request.get".into(),
                        url: origin,
                        max_timeout: 60000,
                        wait_in_seconds: 2,
                        session: SHARED_SESSION.into(),
                        session_ttl_minutes: ttl,
                        ..V1Request::default()
                    },
                    Duration::from_secs(90),
                )
                .await;
            self.mark_session_used(SHARED_SESSION);
            if resp2.status == "ok"
                && let Some(sol2) = resp2.solution
                && !sol2.cookies.is_empty()
            {
                cookies = join_cookies(&sol2.cookies);
                if !sol2.user_agent.is_empty() {
                    user_agent = sol2.user_agent;
                }
                if !sol2.response.is_empty() {
                    body = sol2.response;
                }
                tracing::info!(
                    "flaresolverr: post follow-up probe {domain} returned cookies={}",
                    sol2.cookies.len()
                );
            }
        }
        if cookies.is_empty() {
            self.mark_failure(&domain);
            return Err(FetchError::Flare(format!(
                "flaresolverr: {domain} login POST returned 0 cookies (even after follow-up probe)"
            )));
        }
        self.clear_failure(&domain);
        self.remember_session(&domain, &cookies, &user_agent);
        Ok(BrowserLogin {
            cookies,
            user_agent,
            body,
            turnstile_token: String::new(),
        })
    }

    fn solution_or_fail(
        &self,
        domain: &str,
        resp: crate::flare::V1Response,
    ) -> Result<crate::flare::Solution, FetchError> {
        if resp.status != "ok" {
            self.mark_failure(domain);
            return Err(FetchError::Flare(format!(
                "flaresolverr status={} message={}",
                resp.status, resp.message
            )));
        }
        resp.solution.ok_or_else(|| {
            self.mark_failure(domain);
            FetchError::Flare("flaresolverr: no solution returned".into())
        })
    }

    fn remember_session(&self, domain: &str, cookies: &str, user_agent: &str) {
        let sess = FlareSession {
            cookies: cookies.to_string(),
            user_agent: user_agent.to_string(),
            browser_id: SHARED_SESSION.into(),
            obtained: SystemTime::now(),
        };
        self.cache
            .write()
            .unwrap()
            .insert(domain.to_string(), sess.clone());
        self.sessions.save_flare(domain, &sess);
    }

    // ------------------------------------------------------ сессии браузера

    /// Сессия домена, если не старше часа и с куками: пустая сессия заставляла
    /// бы слать пустой `Cookie`, который Cloudflare отклоняет.
    pub(crate) fn get_flare_session(&self, domain: &str) -> Option<FlareSession> {
        let cache = self.cache.read().unwrap();
        let s = cache.get(domain)?;
        if s.obtained.elapsed().unwrap_or_default() > SESSION_TTL || s.cookies.trim().is_empty() {
            return None;
        }
        Some(s.clone())
    }

    fn clear_flare_session(&self, domain: &str) {
        self.forget_browser_cookies(domain);
        self.cache.write().unwrap().remove(domain);
        self.sessions.delete_flare(domain);
    }

    /// `cookiesForBrowser`: куки вызывающего для браузера — один раз на
    /// изменение (каждая передача стоит браузеру лишнего перехода), без кук
    /// Cloudflare (свою `cf_clearance` браузер получает сам). Пусто — нечего
    /// передавать или браузер их уже держит.
    pub(crate) fn cookies_for_browser(&self, domain: &str, cookie: &str) -> Vec<Cookie> {
        let parsed = parse_browser_cookies(&strip_cf_managed(cookie));
        if parsed.is_empty() {
            return parsed;
        }
        let fp = cookie_fingerprint(&parsed);
        let mut memo = self.browser_cookies.lock().unwrap();
        if memo.get(domain) == Some(&fp) {
            return Vec::new();
        }
        memo.insert(domain.to_string(), fp);
        parsed
    }

    pub(crate) fn forget_browser_cookies(&self, domain: &str) {
        self.browser_cookies.lock().unwrap().remove(domain);
    }

    fn mark_session_used(&self, session: &str) {
        self.last_used
            .lock()
            .unwrap()
            .insert(session.to_string(), Instant::now());
    }

    // ------------------------------------------------- отсрочки и пробы

    pub(crate) fn cooldown_remaining(&self, domain: &str) -> Option<Duration> {
        let st = self.state.lock().unwrap();
        let since = elapsed(st.last_fail.get(domain)?);
        (since < FAIL_COOLDOWN).then(|| FAIL_COOLDOWN - since)
    }

    pub(crate) fn mark_failure(&self, domain: &str) {
        self.state
            .lock()
            .unwrap()
            .last_fail
            .insert(domain.to_string(), Instant::now());
    }

    fn clear_failure(&self, domain: &str) {
        self.state.lock().unwrap().last_fail.remove(domain);
    }

    /// `skipReplay`: осуждённый домен повтор пропускает, но раз в 5 минут один
    /// запрос проверяет, не заработал ли он снова.
    pub(crate) fn skip_replay(&self, domain: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        match st.replay_hostile.get(domain) {
            Some(t) if elapsed(t) < REPLAY_HOSTILE_TTL => {}
            _ => return false,
        }
        if st
            .replay_probe
            .get(domain)
            .is_none_or(|t| elapsed(t) >= REPLAY_RETRY_INTERVAL)
        {
            st.replay_probe.insert(domain.to_string(), Instant::now());
            return false;
        }
        true
    }

    pub(crate) fn clear_replay_hostile(&self, domain: &str) {
        let mut st = self.state.lock().unwrap();
        st.replay_hostile.remove(domain);
        st.replay_probe.remove(domain);
        st.replay_strike.remove(domain);
    }

    pub(crate) fn replay_hostile(&self, domain: &str) -> bool {
        let st = self.state.lock().unwrap();
        st.replay_hostile
            .get(domain)
            .is_some_and(|t| elapsed(t) < REPLAY_HOSTILE_TTL)
    }

    /// `markReplayHostile`: свежий клиренс отвергнут; домен осуждается на
    /// браузер только со второго раза подряд — первый раз сразу после решения
    /// бывает случайным, а осуждение здорового домена стоит отрисовки каждой
    /// страницы на 6 часов.
    pub(crate) fn mark_replay_hostile(&self, domain: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        if st
            .replay_strike
            .get(domain)
            .is_some_and(|t| elapsed(t) < REPLAY_STRIKE_WINDOW)
        {
            st.replay_strike.remove(domain);
            st.replay_hostile.insert(domain.to_string(), Instant::now());
            return true;
        }
        st.replay_strike.insert(domain.to_string(), Instant::now());
        false
    }

    fn recent_challenge_seen(&self, domain: &str) -> bool {
        let st = self.state.lock().unwrap();
        st.last_challenge
            .get(domain)
            .is_some_and(|t| elapsed(t) < PROBE_TTL)
    }

    fn mark_challenge_seen(&self, domain: &str) {
        self.state
            .lock()
            .unwrap()
            .last_challenge
            .insert(domain.to_string(), Instant::now());
    }

    fn clear_challenge_seen(&self, domain: &str) {
        let existed = self
            .state
            .lock()
            .unwrap()
            .last_challenge
            .remove(domain)
            .is_some();
        if existed {
            tracing::info!(
                "flaresolverr: {domain} served direct HTTP without CF challenge — consider fetchmode: standard in config"
            );
        }
    }

    /// `noteNonCFBlock`: 403 или 503 без признаков Cloudflare — сайт отказывает
    /// клиенту, а не просит решить челлендж; браузер не поможет. Раз в час на хост.
    fn note_non_cf_block(&self, domain: &str, raw_url: &str, status: u16) {
        if self.should_report_non_cf_block(domain, status) {
            tracing::warn!(
                "fetcher: {domain} answered {status} with no Cloudflare markers for {raw_url} — this is the site refusing the client (TLS fingerprint, a missing header, an IP block), not a challenge; the browser fallback will not help"
            );
        }
    }

    pub(crate) fn should_report_non_cf_block(&self, domain: &str, status: u16) -> bool {
        if status != 403 && status != 503 || domain.trim().is_empty() {
            return false;
        }
        let mut st = self.state.lock().unwrap();
        if st
            .non_cf_seen
            .get(domain)
            .is_some_and(|t| elapsed(t) < NON_CF_BLOCK_WINDOW)
        {
            return false;
        }
        st.non_cf_seen.insert(domain.to_string(), Instant::now());
        true
    }

    // --------------------------------------------------- браузерная служба

    /// Замок домена: решения одного домена идут по очереди, и ждущие берут
    /// куки первого. Простаивающие 2 часа замки выметаются раз в 64 вызова.
    fn domain_lock(&self, domain: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap();
        let now = Instant::now();
        let mu = {
            let e = locks
                .map
                .entry(domain.to_string())
                .or_insert_with(|| DomainLock {
                    mu: Arc::new(tokio::sync::Mutex::new(())),
                    last_used: now,
                });
            e.last_used = now;
            e.mu.clone()
        };
        locks.sweep += 1;
        if locks.sweep.is_multiple_of(64) {
            locks.map.retain(|k, e| {
                k == domain
                    || elapsed(&e.last_used) <= DOMAIN_LOCK_TTL
                    || Arc::strong_count(&e.mu) > 1
                    || e.mu.try_lock().is_err()
            });
        }
        mu
    }

    async fn acquire_slot(&self) -> Slot {
        let serial = self.config().flaresolverr_go.max_concurrent_solves == 1;
        let s = if serial {
            Some(
                self.serial_sem
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("семафор не закрывается"),
            )
        } else {
            None
        };
        Slot {
            _serial: s,
            _main: self
                .solve_sem
                .clone()
                .acquire_owned()
                .await
                .expect("семафор не закрывается"),
        }
    }

    fn begin_inflight(&self) -> Inflight<'_> {
        self.inflight.fetch_add(1, Ordering::SeqCst);
        Inflight(self)
    }

    /// `noteColdSolveFailure`: после неудачного *холодного* решения служба
    /// браузера пересоздаётся — одна служба проходит только один холодный
    /// челлендж. Неудачная отрисовка (клиренс уже есть) — не повод.
    async fn note_cold_solve_failure(&self, domain: &str, have_clearance: bool) {
        if !have_clearance {
            self.recycle_flare_service(&format!("cold solve failed for {domain}"))
                .await;
        }
    }

    /// `recycleFlareService`: пересоздать службу, не чаще раза в 5 минут.
    /// Куки сессий остаются: полученный клиренс по-прежнему повторяем.
    pub(crate) async fn recycle_flare_service(&self, reason: &str) -> bool {
        if self.shutdown.load(Ordering::SeqCst) {
            return false;
        }
        {
            let mut last = self.last_recycle.lock().unwrap();
            if last.is_some_and(|t| elapsed(&t) < RECYCLE_INTERVAL) {
                return false;
            }
            *last = Some(Instant::now());
        }
        if !self.flare.recycle(reason).await {
            return false;
        }
        // Сессии старой службы умерли вместе с ней.
        self.last_used.lock().unwrap().clear();
        tracing::info!("flaresolverr: replaced the browser service — {reason}");
        true
    }

    #[cfg(test)]
    pub(crate) fn set_last_recycle(&self, t: Option<Instant>) {
        *self.last_recycle.lock().unwrap() = t;
    }

    #[cfg(test)]
    pub(crate) fn last_recycle(&self) -> Option<Instant> {
        *self.last_recycle.lock().unwrap()
    }

    #[cfg(test)]
    pub(crate) fn put_session(&self, domain: &str, sess: FlareSession) {
        self.cache.write().unwrap().insert(domain.to_string(), sess);
    }

    #[cfg(test)]
    pub(crate) fn age_state(&self, domain: &str, which: &str, by: Duration) {
        let mut st = self.state.lock().unwrap();
        let map = match which {
            "fail" => &mut st.last_fail,
            "hostile" => &mut st.replay_hostile,
            "strike" => &mut st.replay_strike,
            "probe" => &mut st.replay_probe,
            _ => unreachable!(),
        };
        if let Some(t) = map.get_mut(domain) {
            *t = t.checked_sub(by).expect("Instant в прошлом");
        }
    }
}

fn tracker_cookie(tracker: &TrackerSettings, extra: &str) -> String {
    if extra.trim().is_empty() {
        tracker.cookie.clone()
    } else {
        merge_cookies(&tracker.cookie, extra)
    }
}

/// `isCloudflareChallenge`: тело — промежуточная страница Cloudflare, а не
/// сама страница. `/cdn-cgi/challenge-platform/` признаком не считается:
/// Cloudflare вставляет этот скрипт в каждую страницу. Смотрятся первые 64 КБ.
pub fn is_cloudflare_challenge(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    let scan = &body[..body.len().min(64 * 1024)];
    [
        &b"<title>Just a moment"[..],
        b"window._cf_chl_opt",
        b"cf-browser-verification",
        b"Checking your browser before accessing",
    ]
    .iter()
    .any(|m| scan.windows(m.len()).any(|w| w == *m))
}

/// `extractDomain`: хост адреса в нижнем регистре, без порта.
pub fn extract_domain(raw_url: &str) -> String {
    match url::Url::parse(raw_url) {
        Ok(u) => u
            .host_str()
            .unwrap_or("")
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_lowercase(),
        Err(_) if raw_url.contains("://") => raw_url.to_string(),
        Err(_) => String::new(),
    }
}

/// `originURL`: `схема://хост/`; негодный адрес — как есть.
pub fn origin_url(raw_url: &str) -> String {
    match url::Url::parse(raw_url) {
        Ok(u) if u.host_str().is_some_and(|h| !h.is_empty()) => {
            let host = u.host_str().unwrap();
            match u.port() {
                Some(p) => format!("{}://{host}:{p}/", u.scheme()),
                None => format!("{}://{host}/", u.scheme()),
            }
        }
        _ => raw_url.to_string(),
    }
}

/// `looksLikeBinaryDownload`: адрес, по которому обычно отдают файл.
pub fn looks_like_binary_download(raw_url: &str) -> bool {
    let Ok(u) = url::Url::parse(raw_url) else {
        return false;
    };
    let path = u.path().to_lowercase();
    [".torrent", ".zip", ".rar", ".7z"]
        .iter()
        .any(|s| path.ends_with(s))
        || [
            "/download.php",
            "/dl.php",
            "/gettorrent",
            "/get_torrent",
            "/torrent/download",
        ]
        .iter()
        .any(|s| path.contains(s))
}

#[cfg(test)]
#[path = "fetcher_tests.rs"]
mod tests;
