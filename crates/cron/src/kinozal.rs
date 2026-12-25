//! kinozal.guru — порт `cron/kinozal` из jacred-go.
//!
//! Каталог и `get_srv_details.php` требуют входа. Сохранённая сессия
//! доказывается одной страницей до каждого обхода; протухшая получает ровно
//! одну попытку входа и повторную пробу. Сам вход идёт обычным Chrome-клиентом
//! с браузерным `cf_clearance`, а если POST формы получил managed challenge —
//! той же формой через браузер.
//!
//! Отличия от Go:
//! - вложенные карты задач обходятся в порядке `BTreeMap`, тогда как порядок
//!   `map` в Go случаен; это делает журнал запросов и `parselatest` стабильными;
//! - пауза `parseDelay` остаётся настоящей, как у остальных Rust-парсеров.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{
    FetchOptions, cookie_names, decode_cp1251, domain_from_host, go_duration, merge_cookies,
};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, gostr, gourl, merge_torrent};

use crate::cycle::{self, Cycle, NestedTasks, Task};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, go_replace, html_unescape};
use crate::{CronError, Ctx, ParseResult, ParserLog, RunFlag};

pub const TRACKER: &str = "kinozal";
const NEVER: &str = "0001-01-01T00:00:00";

pub const PARSE_CATS: [&str; 25] = [
    "45", "46", "8", "6", "15", "17", "35", "39", "13", "14", "24", "11", "9", "47", "18", "37",
    "12", "10", "7", "16", "49", "50", "21", "22", "20",
];

pub const LOGIN_COOLDOWN: Duration = Duration::from_secs(2 * 60);
pub const LOGIN_CF_COOLDOWN: Duration = Duration::from_secs(15 * 60);
/// `errLoginCooldown`: пауза обычного входа; `relogin` её не считает ошибкой.
const LOGIN_COOLDOWN_ERR: &str = "kinozal: login on cooldown: not authorized";
pub const VIEW_LIMIT_COOLDOWN: Duration = Duration::from_secs(30 * 60);

static BROWSE_PAGES: LazyLock<Regex> =
    LazyLock::new(|| re(r#"page=([0-9]+)[^"]*"[^>]*>[0-9]+</a></li><li><a rel="next""#));
static ROW_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"<tr class=('first bg'|bg)>"));
static CLEAN_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[\n\r\t\x{00A0} ]+"));
static DATE_ONLY: LazyLock<Regex> =
    LazyLock::new(|| re(r"<td class='s'>([0-9]{2}\.[0-9]{2}\.[0-9]{4}) в [0-9]{2}:[0-9]{2}</td>"));

static MOVIE_MAIN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^\(/]+) (\([^\)/]+\) )?/ ([^\(/]+) (\([^\)/]+\) )?/ ([0-9]{4})"));
static MOVIE_SHORT: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(]+) / ([0-9]{4})"));
static RUS_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^([^\(/]+) (\([^\)/]+\) )?\([0-9\-]+ сезоны?: [^\)/]+\) ([^/]+ )?/ ([0-9]{4})")
});
static RUS_SERIES: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^\(/]+) (\([^\)/]+\) )?\([^\)/]+\) ([^/]+ )?/ ([0-9]{4})"));
static FOR_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^([^\(/]+) (\([^\)/]+\) )?\([0-9\-]+ сезоны?: [^\)/]+\) ([^/]+ )?/ ([^\(/]+) / ([0-9]{4})")
});
static FOR_SERIES: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^([^\(/]+) (\([^\)/]+\) )?\([^\)/]+\) ([^/]+ )?/ ([^\(/]+) / ([0-9]{4})")
});
static FOR_SHORT: LazyLock<Regex> = LazyLock::new(|| re(r"^([^\(/]+) / ([^\(/]+) / ([0-9]{4})"));
static TV_MAIN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^\(/]+) (\([^\)/]+\) )?/ ([^\(/]+) / ([0-9]{4})"));
static TV_SHORT: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(]+) (\([^\)/]+\) )?/ ([0-9]{4})"));

static MP1: LazyLock<Regex> = LazyLock::new(|| re(r#"(?is)href="/(details.php\?id=[0-9]+)""#));
static MP2: LazyLock<Regex> = LazyLock::new(|| re(r#"(?is)class="r[0-9]+">([^<]+)</a>"#));
static MP3: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<td class='sl_s'>([0-9]+)</td>"));
static MP4: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<td class='sl_p'>([0-9]+)</td>"));
static MP5: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?is)<td class='s'>([0-9\.,]+ (КБ|МБ|ГБ|ТБ))</td>"));

static ID_URL: LazyLock<Regex> = LazyLock::new(|| re(r"\?id=([0-9]+)"));
static KINOZAL_TITLE: LazyLock<Regex> = LazyLock::new(|| re(r"Кинозал\.[^<]*</title>"));
static HASH: LazyLock<Regex> = LazyLock::new(|| re(r"<ul><li>Инфо хеш: +([^<]+)</li>"));
static UID_COOKIE: LazyLock<Regex> = LazyLock::new(|| re(r"uid=([0-9]+)"));
static PASS_COOKIE: LazyLock<Regex> = LazyLock::new(|| re(r"pass=([^;]+)(;|$)"));
static FALLBACK_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|/|\(|\|)"));
static DATE_LEADING_ZERO: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]\."));
static VIEW_LIMIT: LazyLock<Regex> = LazyLock::new(|| re(r"раздач в сутки"));

static MONTH_SUBSTS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r" янв\.? ", ".01."),
        (r" февр?\.? ", ".02."),
        (r" март?\.? ", ".03."),
        (r" апр\.? ", ".04."),
        (r" май ", ".05."),
        (r" июнь?\.? ", ".06."),
        (r" июль?\.? ", ".07."),
        (r" авг\.? ", ".08."),
        (r" сент?\.? ", ".09."),
        (r" окт\.? ", ".10."),
        (r" нояб?\.? ", ".11."),
        (r" дек\.? ", ".12."),
        (r" январ(ь|я)?\.? ", ".01."),
        (r" феврал(ь|я)?\.? ", ".02."),
        (r" марта?\.? ", ".03."),
        (r" апрел(ь|я)?\.? ", ".04."),
        (r" май?я?\.? ", ".05."),
        (r" июн(ь|я)?\.? ", ".06."),
        (r" июл(ь|я)?\.? ", ".07."),
        (r" августа?\.? ", ".08."),
        (r" сентябр(ь|я)?\.? ", ".09."),
        (r" октябр(ь|я)?\.? ", ".10."),
        (r" ноябр(ь|я)?\.? ", ".11."),
        (r" декабр(ь|я)?\.? ", ".12."),
        (r" jan ", ".01."),
        (r" feb ", ".02."),
        (r" mar ", ".03."),
        (r" apr ", ".04."),
        (r" may ", ".05."),
        (r" jun ", ".06."),
        (r" jul ", ".07."),
        (r" aug ", ".08."),
        (r" sep ", ".09."),
        (r" oct ", ".10."),
        (r" nov ", ".11."),
        (r" dec ", ".12."),
    ]
    .into_iter()
    .map(|(pat, to)| (re(pat), to))
    .collect()
});

#[derive(Default)]
struct Session {
    cookie: String,
    last_login_attempt: Option<Instant>,
    blocked_until: Option<Instant>,
    block_reason: String,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: tokio::sync::Mutex<NestedTasks>,
    session: Mutex<Session>,
    quota_until: Mutex<Option<Instant>>,
    zone: TimeZone,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let path = cycle::tasks_path(&ctx.data_dir, TRACKER);
        let tasks = cycle::load_nested_tasks(&path).unwrap_or_default();
        let zone = TimeZone::get("Asia/Jerusalem").unwrap_or_else(|_| ctx.local_zone());
        let p = Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: tokio::sync::Mutex::new(tasks),
            session: Mutex::new(Session::default()),
            quota_until: Mutex::new(None),
            zone,
        };
        let (saved, _) = p.ctx.fetcher.sessions().load_auth(&p.domain());
        if !saved.is_empty() {
            p.lock_session().cookie = saved;
            tracing::info!("kinozal: loaded saved cookie from disk");
        }
        p
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.kinozal.clone()
    }

    fn domain(&self) -> String {
        domain_from_host(&request_host(&self.settings()))
    }

    fn lock_session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_quota(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.quota_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `getCookie`: кука входа в памяти (как есть), иначе кука из конфига
    /// без пробелов по краям.
    pub(crate) fn cookie(&self) -> String {
        let cookie = self.lock_session().cookie.clone();
        if !cookie.trim().is_empty() {
            cookie
        } else {
            self.settings().cookie.trim().to_string()
        }
    }

    /// Сохранить только `uid` и `pass`; браузерный `cf_clearance` остаётся в
    /// общей сессии Fetcher и не может затенить более свежий.
    pub(crate) fn accept_login_cookies(&self, set_cookies: &[String]) -> bool {
        let mut uid = String::new();
        let mut pass = String::new();
        for line in set_cookies {
            if uid.is_empty()
                && line.contains("uid=")
                && let Some(c) = UID_COOKIE.captures(line)
            {
                uid = c[1].to_string();
            }
            if pass.is_empty()
                && line.contains("pass=")
                && let Some(c) = PASS_COOKIE.captures(line)
            {
                pass = c[1].to_string();
            }
        }
        if uid.is_empty() || pass.is_empty() {
            return false;
        }
        let cookie = format!("uid={uid}; pass={pass};");
        {
            let mut s = self.lock_session();
            s.cookie = cookie.clone();
            s.blocked_until = None;
            s.block_reason.clear();
        }
        self.ctx
            .fetcher
            .sessions()
            .save_auth(&self.domain(), &cookie);
        tracing::info!("kinozal: login OK — got uid+pass cookies");
        true
    }

    pub(crate) fn note_login_cooldown(&self, duration: Duration, reason: &str) {
        let mut s = self.lock_session();
        s.blocked_until = Instant::now().checked_add(duration);
        s.block_reason = reason.to_string();
    }

    #[cfg(test)]
    pub(crate) fn login_cooldown_remaining(&self) -> Option<(Duration, String)> {
        let s = self.lock_session();
        if let Some(until) = s.blocked_until
            && let Some(left) = until.checked_duration_since(Instant::now())
            && !left.is_zero()
        {
            return Some((left, s.block_reason.clone()));
        }
        let elapsed = s.last_login_attempt?.elapsed();
        (elapsed < LOGIN_COOLDOWN)
            .then(|| (LOGIN_COOLDOWN - elapsed, "recent login attempt".into()))
    }

    #[cfg(test)]
    pub(crate) fn expire_login_cooldown(&self) {
        let mut s = self.lock_session();
        s.blocked_until = None;
        s.block_reason.clear();
        s.last_login_attempt = Instant::now().checked_sub(LOGIN_COOLDOWN + Duration::from_secs(1));
    }

    pub(crate) async fn take_login(&self) -> Result<(), CronError> {
        let ts = self.settings();
        let host = request_host(&ts).trim_end_matches('/').to_string();
        if host.is_empty() || ts.login.u.trim().is_empty() {
            return Err(CronError::not_authorized(
                "kinozal: login is not configured",
            ));
        }

        {
            let mut s = self.lock_session();
            if let Some(until) = s.blocked_until
                && let Some(left) = until.checked_duration_since(Instant::now())
                && !left.is_zero()
            {
                return Err(CronError::not_authorized(format!(
                    "kinozal: not retrying login for {} — {}",
                    go_duration(left),
                    s.block_reason
                )));
            }
            if let Some(last) = s.last_login_attempt {
                let elapsed = last.elapsed();
                if elapsed < LOGIN_COOLDOWN {
                    // Как `fmt.Errorf("%w for %s", errLoginCooldown, …)`:
                    // «not authorized» стоит в середине текста.
                    return Err(CronError {
                        message: format!(
                            "{LOGIN_COOLDOWN_ERR} for {}",
                            go_duration(LOGIN_COOLDOWN - elapsed)
                        ),
                        not_authorized: true,
                    });
                }
            }
            s.last_login_attempt = Some(Instant::now());
        }

        let login_url = format!("{host}/takelogin.php");
        tracing::info!("kinozal: attempting login to {host} as {}", ts.login.u);
        let mut ua = ts.user_agent.trim().to_string();
        let mut post_cookie = ts.cookie.trim().to_string();
        let (flare_cookie, flare_ua) = self.ctx.fetcher.get_flare_cookies(&login_url).await;
        if !flare_cookie.is_empty() {
            post_cookie = merge_cookies(&post_cookie, &flare_cookie);
            if ua.is_empty() {
                ua = flare_ua;
            }
            tracing::info!("kinozal: login using cf_clearance from flaresolverr");
        }

        let form = encode_login_form(&ts.login.u, &ts.login.p);
        let mut post_ts = ts.clone();
        post_ts.cookie = post_cookie.clone();
        post_ts.fetch_mode = "standard".into();
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.clone().into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            user_agent: ua,
            extra_headers: kinozal_headers(&host),
            no_redirect: true,
            ..FetchOptions::default()
        };
        let res = self
            .ctx
            .fetcher
            .request(&login_url, &post_ts, opts)
            .await
            // `%w` над ошибкой запроса, а не над `ErrNotAuthorized`.
            .map_err(|e| CronError::new(format!("kinozal: login HTTP error: {e}")))?;
        let mitigated = res.header("cf-mitigated").unwrap_or_default();
        tracing::info!(
            "kinozal: login response status={} cf-mitigated={mitigated:?}",
            res.status
        );
        let set_cookies = res.set_cookies();
        if self.accept_login_cookies(&set_cookies) {
            return Ok(());
        }

        if mitigated == "challenge" || looks_like_cf_challenge(&decode_kinozal_body(&res.body)) {
            tracing::info!(
                "kinozal: login POST was challenged by cloudflare — retrying through the browser"
            );
            match self
                .login_via_browser(&login_url, &form, &post_cookie)
                .await
            {
                Ok(cookies) if self.accept_login_cookies(&cookies) => return Ok(()),
                Ok(_) => {}
                Err(e) => tracing::info!("kinozal: browser login failed: {e}"),
            }
            self.note_login_cooldown(LOGIN_CF_COOLDOWN, "cloudflare challenge on the login form");
            return Err(CronError::not_authorized(
                "kinozal: login blocked by a cloudflare challenge, credentials were never checked",
            ));
        }

        let refs: Vec<&str> = set_cookies.iter().map(String::as_str).collect();
        Err(CronError::not_authorized(format!(
            "kinozal: takelogin.php set [{}], need uid+pass",
            cookie_names(&refs)
        )))
    }

    pub(crate) async fn login_via_browser(
        &self,
        login_url: &str,
        post_data: &str,
        cookie: &str,
    ) -> Result<Vec<String>, CronError> {
        let (cookie_str, _) = self
            .ctx
            .fetcher
            .post_via_browser(login_url, post_data, cookie)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        Ok(cookie_str
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub(crate) async fn ensure_login(&self) -> Result<(), CronError> {
        if !self.cookie().is_empty() {
            return Ok(());
        }
        self.take_login().await?;
        if self.cookie().is_empty() {
            return Err(CronError::not_authorized(
                "kinozal: login produced no session cookie",
            ));
        }
        Ok(())
    }

    async fn relogin(&self) -> Result<(), CronError> {
        match self.take_login().await {
            Err(e) if e.message.starts_with(LOGIN_COOLDOWN_ERR) => Ok(()),
            other => other,
        }
    }

    pub(crate) async fn authorize(&self) -> Result<(), CronError> {
        let mut body = match self.fetch_browse(PARSE_CATS[0], 0, "").await {
            Ok(body) => body,
            Err(e) => {
                tracing::info!("kinozal: authorization probe failed: {e}");
                String::new()
            }
        };
        if let (true, marker_missing) = logged_in(&body) {
            if marker_missing {
                tracing::info!(
                    "kinozal: authorized, but the >Выход</a> marker is gone — the listing itself was used as proof"
                );
            }
            return Ok(());
        }

        self.take_login().await?;
        body = self.fetch_browse(PARSE_CATS[0], 0, "").await.map_err(|e| {
            CronError::not_authorized(format!(
                "kinozal: browse.php still unreachable after a fresh login: {e}"
            ))
        })?;
        if !logged_in(&body).0 {
            return Err(CronError::not_authorized(
                "kinozal: browse.php is served to a guest even after a fresh login",
            ));
        }
        Ok(())
    }

    async fn fetch_browse(&self, cat: &str, page: i64, arg: &str) -> Result<String, CronError> {
        self.fetch_browse_len(cat, page, arg)
            .await
            .map(|(text, _)| text)
    }

    /// `fetchBrowse`: текст страницы и его длина в байтах, как `len` у Go
    /// (тело, которое не читается как CP1251, Go оставляет сырыми байтами).
    async fn fetch_browse_len(
        &self,
        cat: &str,
        page: i64,
        arg: &str,
    ) -> Result<(String, usize), CronError> {
        let mut ts = self.settings();
        let host = request_host(&ts).trim_end_matches('/').to_string();
        let raw_url = format!("{host}/browse.php?c={cat}&page={page}{arg}");
        let cookie = self.cookie();
        if !cookie.is_empty() {
            ts.cookie = cookie;
        }
        let res = self
            .ctx
            .fetcher
            .get(&raw_url, &ts)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Err(CronError::new(format!(
                "kinozal: browse.php c={cat} page={page} answered HTTP {}",
                res.status
            )));
        }
        Ok(browse_text(&res.body))
    }

    pub(crate) async fn parse_page(
        &self,
        cat: &str,
        page: i64,
        arg: &str,
    ) -> Result<Vec<Torrent>, CronError> {
        let (mut body, len) = self.fetch_browse_len(cat, page, arg).await?;
        if body.is_empty() || !KINOZAL_TITLE.is_match(&body) {
            tracing::info!(
                "kinozal: c={cat} page={page} is not a kinozal listing ({len} bytes) — re-authenticating"
            );
            self.relogin().await?;
            let len;
            (body, len) = self.fetch_browse_len(cat, page, arg).await?;
            if body.is_empty() || !KINOZAL_TITLE.is_match(&body) {
                return Err(CronError::not_authorized(format!(
                    "kinozal: c={cat} page={page} returned {len} bytes that are not a kinozal listing after a fresh login"
                )));
            }
            tracing::info!("kinozal: re-login recovered c={cat} page={page}");
        }
        // Список без «Выход»: строки разбираются, а сессия освежается.
        if (self.cookie().is_empty() || !body.contains(">Выход</a>"))
            && let Err(e) = self.relogin().await
        {
            tracing::info!("kinozal: mid-run re-login skipped: {e}");
        }
        Ok(parse_page_html(
            &self.settings().host,
            cat,
            &body,
            &self.ctx.local_zone(),
        ))
    }

    pub(crate) fn view_limit_in_force(&self) -> bool {
        self.lock_quota()
            .is_some_and(|until| Instant::now() < until)
    }

    pub(crate) fn note_view_limit(&self) -> bool {
        let mut until = self.lock_quota();
        let first = !until.is_some_and(|t| Instant::now() < t);
        *until = Instant::now().checked_add(VIEW_LIMIT_COOLDOWN);
        first
    }

    #[cfg(test)]
    pub(crate) fn expire_view_limit(&self) {
        *self.lock_quota() = Instant::now().checked_sub(Duration::from_secs(1));
    }

    async fn resolve_magnet(&self, detail_url: &str) -> Result<String, CronError> {
        let Some(captures) = ID_URL.captures(detail_url) else {
            return Ok(String::new());
        };
        let id = captures.get(1).map_or("", |m| m.as_str());
        if self.view_limit_in_force() {
            return Err(CronError::new(
                "kinozal: the account's daily view limit is spent",
            ));
        }

        let ts = self.settings();
        let host = request_host(&ts).trim_end_matches('/').to_string();
        let url = format!("{host}/get_srv_details.php?id={id}&action=2");
        let result = self
            .ctx
            .fetcher
            .request(
                &url,
                &ts,
                FetchOptions {
                    method: "GET".into(),
                    extra_cookie: self.cookie(),
                    user_agent: ts.user_agent.trim().to_string(),
                    extra_headers: kinozal_headers(&host),
                    ..FetchOptions::default()
                },
            )
            .await
            .map_err(|e| {
                tracing::info!("kinozal: resolveMagnet id={id} error: {e}");
                CronError::new(e.to_string())
            })?;
        let text = decode_kinozal_body(&result.body);
        if let Some(c) = HASH.captures(&text) {
            let hash = c.get(1).map_or("", |m| m.as_str()).trim();
            if !hash.is_empty() {
                return Ok(format!("magnet:?xt=urn:btih:{hash}"));
            }
        }
        if is_view_limit(&text) {
            if self.note_view_limit() {
                tracing::info!(
                    "kinozal: the account's daily view limit is spent — {:?}. No further magnet lookups for {}. Listings keep parsing and stored magnets keep being reused; only new rows are left without one",
                    text.trim(),
                    go_duration(VIEW_LIMIT_COOLDOWN)
                );
            }
            return Err(CronError::new(
                "kinozal: the account's daily view limit is spent",
            ));
        }
        let refs = [&self.cookie()];
        if text.len() < 500 {
            tracing::info!(
                "kinozal: resolveMagnet id={id} FAILED status={} cookie=[{}] body={text:?}",
                result.status,
                cookie_names(&refs)
            );
        } else {
            tracing::info!(
                "kinozal: resolveMagnet id={id} FAILED status={} cookie=[{}] bodyLen={}",
                result.status,
                cookie_names(&refs),
                text.len()
            );
        }
        Ok(String::new())
    }

    /// `saveTorrents`: magnet берётся отдельным GET к
    /// `get_srv_details.php`; сохранённый magnet переиспользуется, пока
    /// название не изменилось.
    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        let cfg = self.ctx.config();
        let ts = self.settings();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && ts.log,
        );
        let mut counts = crate::Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();

        for mut incoming in torrents {
            let key = ulov_filedb::name_to_hash(
                &as_string(incoming.get("name")),
                &as_string(incoming.get("originalname")),
            );
            if key.trim().is_empty() || key == ":" {
                counts.skipped += 1;
                continue;
            }
            if !buckets.contains_key(&key) {
                let db = self.ctx.db.clone();
                let read_key = key.clone();
                let bucket = tokio::task::spawn_blocking(move || db.open_draft(&read_key))
                    .await
                    .map_err(|e| CronError::new(e.to_string()))?
                    .map_err(|e| CronError::new(e.to_string()))?;
                buckets.insert(key.clone(), bucket);
            }

            let url = as_string(incoming.get("url")).trim().to_string();
            if url.is_empty() {
                counts.skipped += 1;
                continue;
            }
            let existing = buckets[&key].get(&url).cloned().flatten();
            let need_magnet = existing.as_ref().is_none_or(|old| {
                as_string(old.get("title")) != as_string(incoming.get("title"))
                    || as_string(old.get("magnet")).trim().is_empty()
            });
            if need_magnet {
                let magnet = match self.resolve_magnet(&url).await {
                    Ok(magnet) => magnet,
                    Err(_) => {
                        plog.failed(&url, &as_string(incoming.get("title")));
                        counts.failed += 1;
                        continue;
                    }
                };
                if magnet.is_empty() {
                    plog.failed(&url, &as_string(incoming.get("title")));
                    counts.failed += 1;
                    continue;
                }
                incoming.insert("magnet".into(), magnet.into());
            }

            let had_record = existing.is_some();
            let merged = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            let bucket = buckets.get_mut(&key).expect("bucket was loaded");
            if !merged.changed {
                // `MergeTorrent` в Go меняет существующую map на месте даже
                // при тихом результате (например, всегда заменяет `types`).
                if had_record && let Some(torrent) = merged.torrent {
                    bucket.insert(url, Some(torrent));
                }
                counts.skipped += 1;
                continue;
            }
            let title = as_string(incoming.get("title")).into_owned();
            bucket.insert(url.clone(), merged.torrent);
            changed.insert(key, GoTime::now());
            if merged.is_new {
                plog.added(&url, &title);
                counts.added += 1;
            } else {
                plog.updated(&url, &title);
                counts.updated += 1;
            }
        }

        let db = self.ctx.db.clone();
        tokio::task::spawn_blocking(move || {
            for (key, when) in changed {
                if let Some(bucket) = buckets.remove(&key) {
                    db.save_draft(&key, bucket, when);
                }
            }
        })
        .await
        .map_err(|e| CronError::new(e.to_string()))?;
        Ok(counts)
    }

    fn save_tasks(&self, tasks: &NestedTasks) -> Result<(), CronError> {
        cycle::save_nested_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `Parse`: одна страница каждого из 25 разделов.
    pub async fn parse(&self, page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        if let Err(e) = self.ensure_login().await {
            return Err((ParseResult::with_status(crate::STATUS_WORK_LOGIN), e));
        }
        if let Err(e) = self.authorize().await {
            return Err((ParseResult::with_status(crate::STATUS_WORK_LOGIN), e));
        }

        let mut result = ParseResult::with_status("ok");
        let mut per_category = BTreeMap::new();
        tracing::info!(
            "kinozal: starting parse, cookie=[{}]",
            cookie_names(&[&self.cookie()])
        );
        for cat in PARSE_CATS {
            let items = match self.parse_page(cat, page, "").await {
                Ok(items) => items,
                Err(e) => {
                    result.by_category = Some(Box::new(per_category));
                    return Err((result, e));
                }
            };
            result.fetched += items.len();
            per_category.insert(cat.to_string(), items.len());
            if items.is_empty() {
                continue;
            }
            let fetched = items.len();
            let saved = match self.save(items).await {
                Ok(saved) => saved,
                Err(e) => {
                    result.by_category = Some(Box::new(per_category));
                    return Err((result, e));
                }
            };
            result.add(saved);
            tracing::info!(
                "kinozal: cat={cat} fetched={fetched} added={} skipped={} failed={}",
                saved.added,
                saved.skipped,
                saved.failed
            );
        }
        if self.view_limit_in_force() {
            result.status = "rate_limited".into();
        }
        result.by_category = Some(Box::new(per_category));
        tracing::info!(
            "kinozal: done fetched={} added={} skipped={} failed={} status={}",
            result.fetched,
            result.added,
            result.skipped,
            result.failed,
            result.status
        );
        Ok(result)
    }

    /// `UpdateTasksParse`: для каждого раздела и года с текущего до 1990-го
    /// строит страницы `&d=<год>&t=1`.
    pub async fn update_tasks_parse(&self) -> Result<NestedTasks, CronError> {
        self.ensure_login().await?;
        self.authorize().await?;
        let year = jiff::Timestamp::now()
            .to_zoned_datetime(self.zone.clone())
            .year();
        for cat in PARSE_CATS {
            for year in (1990..=year).rev() {
                let arg = format!("&d={year}&t=1");
                let body = match self.fetch_browse(cat, 0, &arg).await {
                    Ok(body) if !body.is_empty() => body,
                    _ => continue,
                };
                let max_page = BROWSE_PAGES
                    .captures(&body)
                    .and_then(|c| c.get(1))
                    .map_or(0, |m| atoi(m.as_str().trim()));
                let mut tasks = self.tasks.lock().await;
                let list = tasks
                    .entry(cat.to_string())
                    .or_default()
                    .entry(arg.clone())
                    .or_default();
                let mut pages: BTreeMap<i64, Task> =
                    list.iter().cloned().map(|t| (t.page, t)).collect();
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
                        "kinozal: updatetasksparse cat={cat} arg={arg:?} maxPage={max_page} pruned={pruned} remaining={}",
                        merged.len()
                    );
                }
                *list = merged;
            }
        }
        let tasks = self.tasks.lock().await;
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    async fn settle(&self, state: &Cycle, cat: &str, arg: &str, page: i64, ok: bool) {
        let mut tasks = self.tasks.lock().await;
        if let Some(list) = tasks.get_mut(cat).and_then(|by_arg| by_arg.get_mut(arg)) {
            for task in list.iter_mut().filter(|task| task.page == page) {
                if cycle::note_attempt(TRACKER, task, Some(state), ok) && ok {
                    task.mark_today_in(&self.zone);
                }
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    async fn mark_latest_page_today(&self, cat: &str, page: i64) {
        let mut tasks = self.tasks.lock().await;
        let list = tasks
            .entry(cat.to_string())
            .or_default()
            .entry(String::new())
            .or_default();
        if let Some(task) = list.iter_mut().find(|task| task.page == page) {
            task.mark_today_in(&self.zone);
        } else {
            let mut task = Task::new(page);
            task.mark_today_in(&self.zone);
            list.push(task);
        }
        let _ = self.save_tasks(&tasks);
    }

    /// `ParseAllTask`: страницы годовых аргументов текущего полного цикла.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        self.ensure_login().await?;
        self.authorize().await?;
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        if self.tasks.lock().await.is_empty() {
            tracing::info!("kinozal: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }

        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let (state, pending_at_start, total, snapshot) = {
            let mut tasks = self.tasks.lock().await;
            let zone = &self.zone;
            let (state, pending) = cycle::begin_cycle_nested_with(
                &path,
                &mut tasks,
                true,
                swept_by_parse_all_task,
                |task| updated_today(task, zone),
            );
            let total = cycle::slots_from_nested_map(&mut tasks, swept_by_parse_all_task)
                .0
                .len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (state, pending, total, tasks.clone())
        };

        let total_pages: usize = snapshot
            .values()
            .flat_map(BTreeMap::iter)
            .filter(|(arg, _)| swept_by_parse_all_task(arg))
            .map(|(_, list)| list.len())
            .sum();
        let (mut processed, mut fetched, mut errs) = (0, 0, 0);
        let mut totals = crate::Saved::default();
        for (cat, by_arg) in &snapshot {
            for (arg, list) in by_arg {
                if !swept_by_parse_all_task(arg) {
                    continue;
                }
                for task in list {
                    if !force && !cycle::pending_in_cycle(task, Some(&state)) {
                        continue;
                    }
                    self.ctx.delay(self.settings().parse_delay).await;
                    let items = match self.parse_page(cat, task.page, arg).await {
                        Ok(items) => items,
                        Err(e) => {
                            if e.not_authorized {
                                tracing::info!(
                                    "kinozal: parsealltask stopped at cat={cat} arg={arg} page={} after {processed} pages: {e}",
                                    task.page
                                );
                                return Err(e);
                            }
                            tracing::info!(
                                "kinozal: parsealltask cat={cat} arg={arg} page={} error: {e}",
                                task.page
                            );
                            self.settle(&state, cat, arg, task.page, false).await;
                            errs += 1;
                            continue;
                        }
                    };
                    processed += 1;
                    if items.is_empty() {
                        tracing::info!(
                            "kinozal: parsealltask cat={cat} arg={arg} page={} empty (marking today)",
                            task.page
                        );
                        self.settle(&state, cat, arg, task.page, true).await;
                        continue;
                    }
                    let count = items.len();
                    let saved = match self.save(items).await {
                        Ok(saved) => saved,
                        Err(e) => {
                            tracing::info!(
                                "kinozal: parsealltask cat={cat} arg={arg} page={} save error: {e}",
                                task.page
                            );
                            errs += 1;
                            continue;
                        }
                    };
                    fetched += count;
                    totals.added += saved.added;
                    totals.updated += saved.updated;
                    totals.skipped += saved.skipped;
                    totals.failed += saved.failed;
                    tracing::info!(
                        "kinozal: parsealltask cat={cat} arg={arg} page={} fetched={count} added={} skipped={} failed={}",
                        task.page,
                        saved.added,
                        saved.skipped,
                        saved.failed
                    );
                    self.settle(&state, cat, arg, task.page, true).await;
                }
            }
        }
        let pending_left = {
            let mut tasks = self.tasks.lock().await;
            cycle::count_pending_nested(&mut tasks, &state, swept_by_parse_all_task)
        };
        tracing::info!(
            "kinozal: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{total}",
            state.cycle_id
        );
        tracing::info!(
            "kinozal: parsealltask done processed={processed}/{total_pages} fetched={fetched} added={} updated={} skipped={} failed={} errors={errs}",
            totals.added,
            totals.updated,
            totals.skipped,
            totals.failed
        );
        Ok("ok".into())
    }

    /// `ParseLatest`: страницы 0..`pages-1` каждого раздела; отдельный
    /// пустой аргумент в карте задач не входит в полный цикл.
    pub async fn parse_latest(&self, pages: i64) -> Result<String, CronError> {
        let Some(_latest) = RunFlag::try_take(&self.latest) else {
            return Ok("work".into());
        };
        self.ensure_login().await?;
        self.authorize().await?;
        let pages = if pages <= 0 { 100 } else { pages.min(100) };
        let mut lines = Vec::new();
        let (mut processed, mut fetched, mut errs) = (0, 0, 0);
        let mut totals = crate::Saved::default();
        for cat in PARSE_CATS {
            for page in 0..pages {
                self.ctx.delay(self.settings().parse_delay).await;
                let items = match self.parse_page(cat, page, "").await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!("kinozal: parselatest cat={cat} page={page} error: {e}");
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "kinozal: parselatest cat={cat} page={page} empty (marking today)"
                    );
                    self.mark_latest_page_today(cat, page).await;
                    continue;
                }
                let count = items.len();
                let saved = match self.save(items).await {
                    Ok(saved) => saved,
                    Err(e) => {
                        tracing::info!(
                            "kinozal: parselatest cat={cat} page={page} save error: {e}"
                        );
                        errs += 1;
                        continue;
                    }
                };
                fetched += count;
                totals.added += saved.added;
                totals.updated += saved.updated;
                totals.skipped += saved.skipped;
                totals.failed += saved.failed;
                tracing::info!(
                    "kinozal: parselatest cat={cat} page={page} fetched={count} added={} skipped={} failed={}",
                    saved.added,
                    saved.skipped,
                    saved.failed
                );
                self.mark_latest_page_today(cat, page).await;
                lines.push(format!("{cat} - {page}"));
            }
        }
        tracing::info!(
            "kinozal: parselatest done processed={processed} fetched={fetched} added={} updated={} skipped={} failed={} errors={errs}",
            totals.added,
            totals.updated,
            totals.skipped,
            totals.failed
        );
        if lines.is_empty() {
            Ok("ok".into())
        } else {
            Ok(format!("{}\n", lines.join("\n")))
        }
    }
}

pub(crate) fn request_host(ts: &TrackerSettings) -> String {
    if !ts.alias.trim().is_empty() {
        ts.alias.trim().to_string()
    } else {
        ts.host.trim().to_string()
    }
}

pub(crate) fn encode_login_form(user: &str, password: &str) -> String {
    [("password", password), ("returnto", ""), ("username", user)]
        .iter()
        .map(|(k, v)| format!("{k}={}", gourl::query_escape(v.as_bytes())))
        .collect::<Vec<_>>()
        .join("&")
}

fn kinozal_headers(host: &str) -> Vec<(String, String)> {
    let host = host.trim_end_matches('/');
    [
        ("Cache-Control", "no-cache".to_string()),
        ("DNT", "1".to_string()),
        ("Origin", host.to_string()),
        ("Pragma", "no-cache".to_string()),
        ("Referer", format!("{host}/")),
        ("Upgrade-Insecure-Requests", "1".to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// Тело `browse.php`, как его читает `fetchBrowse`: CP1251, если в нём
/// есть «Кинозал», иначе байты как есть (негодный UTF-8 — U+FFFD на байт).
/// Вторым — длина строки Go.
pub(crate) fn browse_text(body: &[u8]) -> (String, usize) {
    let text = decode_cp1251(body);
    if text.contains("Кинозал") {
        let len = text.len();
        return (text, len);
    }
    (crate::gojson::go_lossy_utf8(body).into_owned(), body.len())
}

/// `decodeKinozalBody`: UTF-8, если байты годны, иначе CP1251.
pub(crate) fn decode_kinozal_body(body: &[u8]) -> String {
    match std::str::from_utf8(body) {
        Ok(s) => s.to_string(),
        Err(_) => decode_cp1251(body),
    }
}

pub(crate) fn logged_in(body: &str) -> (bool, bool) {
    if body.contains(">Выход</a>") {
        return (true, false);
    }
    if KINOZAL_TITLE.is_match(body) && ROW_SPLIT.is_match(body) {
        return (true, true);
    }
    (false, false)
}

pub(crate) fn looks_like_cf_challenge(body: &str) -> bool {
    if KINOZAL_TITLE.is_match(body) {
        return false;
    }
    body.contains("cf_chl_opt")
        || body.contains("orchestrate/chl_page")
        || body.contains("<title>Just a moment")
}

pub(crate) fn is_view_limit(body: &str) -> bool {
    VIEW_LIMIT.is_match(body)
}

pub(crate) fn replace_bad_names(s: &str) -> String {
    go_replace(s, &[("Ванда/Вижн ", "ВандаВижн "), ("Ё", "Е"), ("ё", "е")])
}

fn match_clean(re: &Regex, row: &str, group: usize) -> String {
    let Some(c) = re.captures(row) else {
        return String::new();
    };
    let Some(m) = c.get(group) else {
        return String::new();
    };
    let unescaped = html_unescape(m.as_str().trim());
    CLEAN_SPACE.replace_all(&unescaped, " ").trim().to_string()
}

pub(crate) fn parse_page_html(host: &str, cat: &str, body: &str, local: &TimeZone) -> Vec<Torrent> {
    let body = replace_bad_names(body);
    let host = host.trim_end_matches('/');
    let now = GoTime::now();
    let now_text = gotime::format_rfc3339_nano(now);
    let mut out = Vec::new();
    for row in ROW_SPLIT.split(&body).skip(1) {
        if row.trim().is_empty() {
            continue;
        }
        let create_time = if row.contains("<td class='s'>сегодня") {
            Some(now)
        } else if row.contains("<td class='s'>вчера") {
            Some(day_before(now))
        } else {
            DATE_ONLY
                .captures(row)
                .and_then(|c| parse_create_time(&c[1], "02.01.2006", local))
        };
        let Some(create_time) = create_time.filter(|t| !t.is_zero()) else {
            continue;
        };
        let url_path = match_clean(&MP1, row, 1);
        let title = match_clean(&MP2, row, 1);
        let sid_raw = match_clean(&MP3, row, 1);
        let pir_raw = match_clean(&MP4, row, 1);
        let size_name = match_clean(&MP5, row, 1);
        if url_path.is_empty()
            || title.is_empty()
            || sid_raw.is_empty()
            || pir_raw.is_empty()
            || size_name.is_empty()
        {
            continue;
        }
        let (mut name, original, relased) = parse_title(cat, &title, row);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        let types = category_types(cat);
        if name.is_empty() || types.is_empty() {
            continue;
        }
        let search_orig = first_non_empty(&[&original, &name]);
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types,
                url: format!("{host}/{}", url_path.trim_start_matches('/')),
                title,
                sid: atoi(&sid_raw),
                pir: atoi(&pir_raw),
                size_name,
                create_time: gotime::format_rfc3339_nano(create_time),
                update_time: now_text.clone(),
                name: name.clone(),
                original_name: original.clone(),
                relased,
                search_name: ulov_filedb::search_name(&name),
                search_orig: ulov_filedb::search_name(search_orig),
                ..TorrentRecord::default()
            }
            .to_map(),
        );
    }
    out
}

fn atoi(digits: &str) -> i64 {
    if digits.is_empty() {
        0
    } else {
        digits.trim().parse().unwrap_or(i64::MAX)
    }
}

fn day_before(now: GoTime) -> GoTime {
    const NANOS_PER_SECOND: i128 = 1_000_000_000;
    const NANOS_PER_DAY: i128 = 86_400 * NANOS_PER_SECOND;
    let nanos = now.unix_nanos().saturating_sub(NANOS_PER_DAY);
    GoTime::from_unix(
        i64::try_from(nanos.div_euclid(NANOS_PER_SECOND)).unwrap_or(i64::MIN),
        i64::try_from(nanos.rem_euclid(NANOS_PER_SECOND)).unwrap_or(0),
    )
}

pub(crate) fn parse_title(cat: &str, title: &str, row: &str) -> (String, String, i64) {
    let mut name = String::new();
    let mut original = String::new();
    let mut relased = 0;
    if movie_category(cat) {
        if let Some(c) = MOVIE_MAIN.captures(title) {
            name = c[1].trim().to_string();
            original = c[3].trim().to_string();
            relased = atoi(c[5].trim());
        } else if let Some(c) = MOVIE_SHORT.captures(title) {
            name = c[1].trim().to_string();
            relased = atoi(c[2].trim());
        }
    } else if matches!(cat, "45" | "22") {
        if row.contains("сезон") {
            if let Some(c) = RUS_SEASON.captures(title) {
                name = c[1].trim().to_string();
                relased = atoi(c[4].trim());
            }
        } else if let Some(c) = RUS_SERIES.captures(title) {
            name = c[1].trim().to_string();
            relased = atoi(c[4].trim());
        }
    } else if matches!(cat, "46" | "21" | "20") {
        if row.contains("сезон") {
            if let Some(c) = FOR_SEASON.captures(title) {
                name = c[1].trim().to_string();
                original = c[4].trim().to_string();
                relased = atoi(c[5].trim());
            }
        } else if let Some(c) = FOR_SERIES.captures(title) {
            name = c[1].trim().to_string();
            original = c[4].trim().to_string();
            relased = atoi(c[5].trim());
        } else if let Some(c) = FOR_SHORT.captures(title) {
            name = c[1].trim().to_string();
            original = c[2].trim().to_string();
            relased = atoi(c[3].trim());
        }
    } else if matches!(cat, "49" | "50") {
        if let Some(c) = TV_MAIN.captures(title) {
            name = c[1].trim().to_string();
            original = c[3].trim().to_string();
            relased = atoi(c[4].trim());
        } else if let Some(c) = TV_SHORT.captures(title) {
            name = c[1].trim().to_string();
            relased = atoi(c[3].trim());
        }
    }
    (
        name.trim().to_string(),
        original.trim().to_string(),
        relased,
    )
}

fn movie_category(cat: &str) -> bool {
    matches!(
        cat,
        "8" | "6"
            | "15"
            | "17"
            | "35"
            | "39"
            | "13"
            | "14"
            | "24"
            | "11"
            | "9"
            | "47"
            | "18"
            | "37"
            | "12"
            | "10"
            | "7"
            | "16"
    )
}

pub(crate) fn category_types(cat: &str) -> Vec<String> {
    let types: &[&str] = if movie_category(cat) {
        &["movie"]
    } else {
        match cat {
            "45" | "46" => &["serial"],
            "49" | "50" => &["tvshow"],
            "21" | "22" => &["multfilm", "multserial"],
            "20" => &["anime"],
            _ => &[],
        }
    };
    types.iter().map(|s| (*s).to_string()).collect()
}

pub(crate) fn fallback_name(title: &str) -> String {
    FALLBACK_SPLIT
        .splitn(title, 2)
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// `parseCreateTime`: строгие раскладки `time.ParseInLocation`, а не
/// нормализация `time.Date` — 30 февраля и 24:00 отбрасываются.
pub(crate) fn parse_create_time(line: &str, format: &str, local: &TimeZone) -> Option<GoTime> {
    let mut line = gostr::to_lower(line.trim());
    for (pat, to) in MONTH_SUBSTS.iter() {
        line = pat.replace_all(&line, *to).into_owned();
    }
    if DATE_LEADING_ZERO.is_match(&line) {
        line.insert(0, '0');
    }
    let mut layouts = Vec::with_capacity(4);
    layouts.push(format);
    for layout in ["02.01.2006 15:04:05", "02.01.2006 15:04", "02.01.2006"] {
        if !layouts.contains(&layout) {
            layouts.push(layout);
        }
    }
    for layout in layouts {
        let dt = match layout {
            "02.01.2006" => parse_dot_date(&line).map(|d| d.at(0, 0, 0, 0)),
            "02.01.2006 15:04" => parse_dot_datetime(&line, false),
            "02.01.2006 15:04:05" => parse_dot_datetime(&line, true),
            _ => None,
        };
        if let Some(dt) = dt
            && let Ok(zoned) = dt.to_zoned_datetime(local.clone())
        {
            let ts = zoned.timestamp();
            return Some(GoTime::from_unix(
                ts.as_second(),
                i64::from(ts.subsec_nanosecond()),
            ));
        }
    }
    None
}

fn parse_dot_date(s: &str) -> Option<jiff::civil::Date> {
    let b = s.as_bytes();
    if b.len() != 10 || b[2] != b'.' || b[5] != b'.' {
        return None;
    }
    let day: i8 = s[0..2].parse().ok()?;
    let month: i8 = s[3..5].parse().ok()?;
    let year: i16 = s[6..10].parse().ok()?;
    jiff::civil::Date::new(year, month, day).ok()
}

fn parse_dot_datetime(s: &str, seconds: bool) -> Option<jiff::civil::DateTime> {
    let expected = if seconds { 19 } else { 16 };
    if s.len() != expected || s.as_bytes().get(10) != Some(&b' ') {
        return None;
    }
    let date = parse_dot_date(&s[..10])?;
    let hour: i8 = s[11..13].parse().ok()?;
    let minute: i8 = s[14..16].parse().ok()?;
    let second: i8 = if seconds { s[17..19].parse().ok()? } else { 0 };
    jiff::civil::Time::new(hour, minute, second, 0)
        .ok()
        .map(|time| jiff::civil::DateTime::from_parts(date, time))
}

/// `Task.UpdatedToday(loc)` kinozal: `parseTaskTime` разбирает строку
/// `time.Parse` (без смещения — UTC, пробелы не обрезаются) по макетам
/// RFC3339Nano, RFC3339, `2006-01-02T15:04:05`, `2006-01-02 15:04:05` и
/// `2006-01-02`; дата в `loc` сравнивается с сегодняшней в `loc`. В отличие
/// от torrentby ([`Task::updated_today_in`]), где строка без смещения
/// читается в `loc`.
pub(crate) fn updated_today(task: &Task, loc: &TimeZone) -> bool {
    let s = task.update_time.as_str();
    if s.trim().is_empty() {
        return false;
    }
    let Some(t) = gotime::parse_dotnet_time(s)
        .or_else(|| gotime::parse_space_datetime(s))
        .or_else(|| crate::knaben::parse_date_only(s))
    else {
        return false;
    };
    if t.is_zero() {
        return false;
    }
    let Ok(ts) = jiff::Timestamp::from_nanosecond(t.unix_nanos()) else {
        return false;
    };
    ts.to_zoned_datetime(loc.clone()).date()
        == jiff::Timestamp::now().to_zoned_datetime(loc.clone()).date()
}

pub(crate) fn swept_by_parse_all_task(arg: &str) -> bool {
    !arg.is_empty()
}

#[cfg(test)]
#[path = "kinozal_tests.rs"]
mod tests;
