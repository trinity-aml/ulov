//! toloka.to — порт `cron/toloka` из jacred-go.
//!
//! - Каталог закрыт: гостя раздел перенаправляет на `login.php`, и `Fetcher`
//!   приносит форму входа с кодом 200. Вход обязателен; сессия — куки
//!   `toloka_sid` и `toloka_data`.
//! - **phpBB toloka меняет `toloka_sid` почти на каждом ответе.** Кука,
//!   замороженная при входе, устаревает через один запрос, и устаревший sid
//!   получает `302 → login.php`. Поэтому `Set-Cookie` каждого ответа
//!   переносится дальше ([`Parser::apply_set_cookie`]): в куку следующего
//!   запроса и в `Data/cookie/<домен>.json`.
//! - Одна форма входа на месте списка — ещё не мёртвая сессия: toloka
//!   перемежает их с нормальными страницами. Мёртвой сессия считается после
//!   трёх подряд; до этого страница — обычная ошибка.
//! - Пауза входа — 5 минут от **любой** попытки, удачной тоже: иначе отказ
//!   страницы покупал бы новый вход каждые 15 секунд.
//! - В списке нет magnet: он берётся из `.torrent` (`download.php`), только
//!   для новых раздач, раздач со сменившимся названием и раздач без magnet.
//!   toloka часто отвечает на него 429; три попытки с паузой 5 и 10 с.
//!
//! Отличия от Go:
//! - magnet — без адресов трекеров. В анонсе `.torrent` toloka — личный ключ
//!   учётной записи (`h=`, один на все раздачи; проверено 2026-12-19), а
//!   magnet раздаётся всем клиентам поиска и `/sync`. Go-шный toloka берёт
//!   `TorrentBytesToMagnet` и публикует ключ; anibelka, mazepa и rudub в Go
//!   анонсы вырезают ровно по этой причине.
//! - Адрес темы и номер `.torrent` разбираются и со ссылками, куда phpBB
//!   дописал sid (см. `TOPIC_URL`): у Go такая страница пустая.
//! - Разделы в `parsealltask` и `parselatest` обходятся по номеру как строке;
//!   в Go это обход карты, и порядок строк ответа `parselatest` случаен.
//! - Паузы 2 с между разделами `parse` (при `parseDelay` 0), 500 мс перед
//!   `.torrent` и повторы после 429 — `Ctx::fixed_pause`: тесты их пропускают.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use regex::Regex;
use sha2::{Digest, Sha256};
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, cookie_names, domain_from_host, go_duration, merge_cookies};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, gourl, merge_torrent, name_to_hash, search_name};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::save::Saved;
use crate::text::{first_non_empty, html_unescape};
use crate::{CronError, Ctx, ParseResult, ParserLog, RunFlag, STATUS_WORK_LOGIN};

pub const TRACKER: &str = "toloka";

/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// Сколько ждать между попытками входа, удачными тоже.
pub const LOGIN_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// `sessionRefusalsBeforeRelogin`: столько страниц подряд с формой входа, и
/// сессия считается мёртвой.
pub const SESSION_REFUSALS_BEFORE_RELOGIN: usize = 3;

/// Пауза между разделами `parse`, если `parseDelay` не задан.
const CATEGORY_PAUSE: Duration = Duration::from_secs(2);

/// Пауза перед каждым `.torrent`.
const MAGNET_PAUSE: Duration = Duration::from_millis(500);

/// Шаг паузы после 429: 5 с перед второй попыткой, 10 с перед третьей.
const RATE_LIMIT_STEP: Duration = Duration::from_secs(5);

/// Разделы `parse`.
pub const PARSE_CATS: [&str; 8] = ["16", "96", "19", "139", "32", "173", "174", "44"];

/// Разделы задач (`updatetasksparse`).
pub const TASK_CATS: [&str; 22] = [
    "16", "32", "19", "44", "127", "84", "42", "124", "125", "96", "173", "139", "174", "140",
    "12", "131", "230", "226", "227", "228", "229", "132",
];

static CLEAN_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[\n\r\t\x{00A0} ]+"));
static MAX_PAGES: LazyLock<Regex> =
    LazyLock::new(|| re(r#">([0-9]+)</a>&nbsp;&nbsp;<a href="[^"]+">наступна</a>"#));
static CREATE_TIME: LazyLock<Regex> =
    LazyLock::new(|| re(r#"class="postdetails">([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2})"#));
// Ответ, в котором phpBB сменил `toloka_sid`, дописывает sid во все ссылки
// страницы (`t677407?sid=…`, `download.php?id=…&amp;sid=…`). Шаблоны Go этого
// хвоста не допускают, и вся страница у Go разбирается как пустая: в
// `parsealltask` она засчитывается пройденной, и её раздачи теряются до
// следующего цикла. Здесь хвост допускается — осознанное отличие от Go.
static TOPIC_URL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<a href="(t[0-9]+)(?:\?sid=[0-9A-Za-z]+)?" class="topictitle""#));
static TITLE: LazyLock<Regex> = LazyLock::new(|| re(r#"class="topictitle">([^<]+)</a>"#));
static SID: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<span class="seedmed" [^>]+><b>([0-9]+)</b></span>"#));
static PIR: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<span class="leechmed" [^>]+><b>([0-9]+)</b></span>"#));
static SIZE_NAME: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<a href="download\.php[^"]+" [^>]+>([^<]+)</a>"#));
static DOWNLOAD_ID: LazyLock<Regex> =
    LazyLock::new(|| re(r#"href="download\.php\?id=([0-9]+)(?:&(?:amp;)?sid=[0-9A-Za-z]+)?""#));
static FIRST_NAME_PART: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|/|\(|\|)"));
static FUNDRAISER: LazyLock<Regex> = LazyLock::new(|| re("(?i)Збір коштів"));

static MOVIE_MAIN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+)/[^/\(\[]+/([^/\(\[]+) \(([0-9]{4})(\)|-)"));
static MOVIE_SHORT: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+)/([^/\(\[]+) \(([0-9]{4})(\)|-)"));
static MOVIE_SERIES: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)"));
static MOVIE_SINGLE: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(\[]+) \(([0-9]{4})(\)|-)"));
static SERIAL_LONG: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^([^/\(\[]+) \([^\)]+\) \([^\)]+\) ?/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)")
});
static SERIAL_BASIC: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+) \([^\)]+\) ?/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)"));
static SERIAL_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+) (\(|\[)[^\)\]]+(\)|\]) ?/([^/\(\[]+) \(([0-9]{4})(\)|-)"));
static SERIAL_SLASH: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+)/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)"));
static SERIAL_TRI: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+)/[^/\(\[]+/([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)"));
static SERIAL_RUS_ONLY: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\[]+) \([^\)]+\) \(([0-9]{4})(\)|-)"));

static COOKIE_SID: LazyLock<Regex> = LazyLock::new(|| re("toloka_sid=([^;]+)(;|$)"));
static COOKIE_DATA: LazyLock<Regex> = LazyLock::new(|| re("toloka_data=([^;]+)(;|$)"));
static USERID: LazyLock<Regex> = LazyLock::new(|| re(r#""userid";i:(-?\d+)"#));

/// Зона дат в задачах (`time.LoadLocation("Asia/Jerusalem")`, без базы зон —
/// постоянные +02:00, как в Go).
fn task_zone() -> TimeZone {
    TimeZone::get("Asia/Jerusalem").unwrap_or_else(|_| {
        TimeZone::fixed(jiff::tz::Offset::from_seconds(2 * 3600).expect("offset"))
    })
}

/// Раздача со страницы и номер её `.torrent` (`parseItem`).
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub torrent: Torrent,
    pub download_id: String,
}

#[derive(Debug, Default)]
struct Session {
    cookie: String,
    /// `lastLoginAttempt`: последняя попытка входа, удачная или нет.
    last_login_attempt: Option<Instant>,
    /// Страниц с формой входа подряд.
    session_rejects: usize,
    login_ua: String,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`: по расписанию `parsealltask`
    /// идёт раз в 5 минут, `parse` — раз в 40, а полный обход длится часами.
    /// Два обхода сразу делили бы одну сессию, один путь входа и один предел
    /// запросов `download.php`.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    session: Mutex<Session>,
    zone: TimeZone,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        let p = Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            session: Mutex::new(Session::default()),
            zone: task_zone(),
        };
        // Сохранённая кука берётся без проверки возраста, как в Go.
        let (saved, _) = p.ctx.fetcher.sessions().load_auth(&p.domain());
        if !saved.is_empty() {
            p.lock_session().cookie = saved;
            tracing::info!("toloka: loaded saved cookie from disk");
        }
        p
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.toloka.clone()
    }

    fn host(&self) -> String {
        self.settings().host.trim_end_matches('/').to_string()
    }

    fn domain(&self) -> String {
        domain_from_host(&self.settings().host)
    }

    fn lock_session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Кука входа, которая сейчас в ходу.
    pub fn cookie(&self) -> String {
        self.lock_session().cookie.clone()
    }

    /// `resetSessionRejects`: каждый прогон считает отказы заново.
    fn reset_session_rejects(&self) {
        self.lock_session().session_rejects = 0;
    }

    /// `ensureCookie`: кука входа; нет её — вход, но не чаще раза в 5 минут.
    pub async fn ensure_cookie(&self) -> Result<String, CronError> {
        {
            let mut s = self.lock_session();
            let cookie = s.cookie.trim();
            if !cookie.is_empty() {
                return Ok(cookie.to_string());
            }
            if let Some(at) = s.last_login_attempt
                && at.elapsed() < LOGIN_COOLDOWN
            {
                let remaining = go_duration(round_to_second(LOGIN_COOLDOWN - at.elapsed()));
                tracing::info!("toloka: login on cooldown for {remaining} after recent failure");
                return Err(CronError::not_authorized(format!(
                    "toloka: login on cooldown for {remaining}"
                )));
            }
            s.last_login_attempt = Some(Instant::now());
        }
        let cookie = self.take_login().await?;
        {
            let mut s = self.lock_session();
            s.cookie = cookie.clone();
            // Отметка попытки переживает успех: пауза значит «не входить
            // чаще раза в 5 минут», а не «не повторять неудачный вход».
            s.last_login_attempt = Some(Instant::now());
        }
        self.ctx
            .fetcher
            .sessions()
            .save_auth(&self.domain(), &cookie);
        Ok(cookie)
    }

    /// `invalidateCookie`: сбросить сессию в памяти и на диске. Пауза входа
    /// остаётся.
    pub fn invalidate_cookie(&self) {
        self.lock_session().cookie.clear();
        self.ctx.fetcher.sessions().delete_auth(&self.domain());
    }

    /// `takeLogin`: POST формы входа общим `Fetcher`, без редиректа. Сессия —
    /// `toloka_sid` и `toloka_data` из `Set-Cookie`; `userid` −1 в
    /// `toloka_data` — гостевая сессия, то есть отказ.
    async fn take_login(&self) -> Result<String, CronError> {
        let ts = self.settings();
        let host = self.host();
        let user = ts.login.u.trim().to_string();
        let pass = ts.login.p.trim().to_string();
        if user.is_empty() || pass.is_empty() {
            tracing::info!("toloka: login skipped — username/password empty in config");
            return Err(CronError::not_authorized(
                "toloka: login credentials missing",
            ));
        }
        let form = encode_login_form(&user, &pass);
        let login_url = format!("{host}/login.php");

        let fetcher = &self.ctx.fetcher;
        let mut ua = ts.user_agent.trim().to_string();
        let mut post_cookie = ts.cookie.trim().to_string();
        let (flare_cookie, flare_ua) = fetcher.get_flare_cookies(&login_url).await;
        if !flare_cookie.is_empty() {
            // Сессия браузера уходит и в POST: phpBB поднимает до учётной
            // записи ту сессию, что уже есть у браузера.
            post_cookie = merge_cookies(&post_cookie, &flare_cookie);
        }
        if ua.is_empty() {
            ua = flare_ua;
        }
        if ua.is_empty() {
            tracing::info!(
                "toloka: login is going out without the browser's User-Agent — if pages are \
                 fetched through flaresolverr the site will refuse this session on the next request"
            );
        }
        tracing::info!("toloka: login as user={user} host={host} ua={ua:?}");

        let mut post_ts = ts.clone();
        post_ts.cookie = post_cookie;
        post_ts.fetch_mode = "standard".into();
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            extra_cookie: String::new(),
            user_agent: ua.clone(),
            extra_headers: vec![
                ("Referer".into(), login_url.clone()),
                ("Origin".into(), host.clone()),
            ],
            no_redirect: true,
        };
        let res = match fetcher.request(&login_url, &post_ts, opts).await {
            Ok(r) => r,
            Err(e) => {
                tracing::info!("toloka: login HTTP error: {e}");
                return Err(CronError::new(e.to_string()));
            }
        };
        let set_cookies = res.set_cookies();
        let (mut sid, mut data) = (String::new(), String::new());
        for line in &set_cookies {
            for part in line.split(',') {
                if let Some(m) = COOKIE_SID.captures(part).and_then(|c| c.get(1)) {
                    sid = m.as_str().trim().to_string();
                }
                if let Some(m) = COOKIE_DATA.captures(part).and_then(|c| c.get(1)) {
                    data = m.as_str().trim().to_string();
                }
            }
        }
        if sid.is_empty() || data.is_empty() {
            tracing::info!(
                "toloka: login FAILED — no toloka_sid/toloka_data cookies (status={} location={:?})",
                res.status,
                res.header("location").unwrap_or_default()
            );
            // Только имена: toloka_data — сама учётная сессия.
            return Err(CronError::not_authorized(format!(
                "toloka: login.php set [{}], need toloka_sid+toloka_data",
                cookie_names(&set_cookies)
            )));
        }
        let decoded = gourl::query_unescape(&data)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        if decoded.contains(r#""userid";i:-1"#) || data.contains("%22userid%22%3Bi%3A-1") {
            tracing::info!(
                "toloka: login FAILED — server returned guest cookie (userid=-1, wrong credentials?)"
            );
            return Err(CronError::not_authorized(
                "toloka: login returned a guest session (userid=-1, credentials refused)",
            ));
        }
        let userid = USERID
            .captures(&decoded)
            .and_then(|c| c.get(1))
            .map_or("", |m| m.as_str());
        let cookie = format!("toloka_sid={sid}; toloka_ssl=1; toloka_data={data};");
        self.lock_session().login_ua = ua.clone();
        tracing::info!(
            "toloka: login OK userid={userid} sid={} ua={ua:?}",
            sid_fingerprint(&cookie)
        );
        Ok(cookie)
    }

    /// `applySetCookie`: куки ответа — в куку следующего запроса, в сессию
    /// парсера (если она есть) и на диск. Удаление (пустое значение) живую
    /// куку не стирает.
    pub fn apply_set_cookie(&self, set_cookies: &[String], current: &str) -> String {
        let fresh: Vec<&str> = set_cookies
            .iter()
            .filter_map(|line| {
                let pair = line.split(';').next().unwrap_or("").trim();
                let (name, value) = pair.split_once('=')?;
                (!name.trim().is_empty() && !value.trim().is_empty()).then_some(pair)
            })
            .collect();
        if fresh.is_empty() {
            return current.to_string();
        }
        let merged = merge_cookies(current, &fresh.join("; "));
        {
            let mut s = self.lock_session();
            if !s.cookie.is_empty() {
                s.cookie = merged.clone();
            }
        }
        self.ctx
            .fetcher
            .sessions()
            .save_auth(&self.domain(), &merged);
        merged
    }

    /// `fetchPageHTML`: страница раздела общим `Fetcher` с кукой входа. На 429
    /// — ещё две попытки; другой ответ не 2xx — ошибка.
    async fn fetch_page_html(&self, cat: &str, page: i64) -> Result<String, CronError> {
        let host = self.host();
        let mut cookie = self.ensure_cookie().await?;
        let mut url = if page > 0 {
            format!("{host}/f{cat}-{}", page.wrapping_mul(45))
        } else {
            format!("{host}/f{cat}")
        };
        url.push_str("?sort=8");
        let ts = self.settings();
        for attempt in 1..=3u32 {
            let res = self
                .ctx
                .fetcher
                .get_ext(&url, &ts, &cookie, "")
                .await
                .map_err(|e| CronError::new(e.to_string()))?;
            cookie = self.apply_set_cookie(&res.set_cookies(), &cookie);
            if res.status == 429 && attempt < 3 {
                self.ctx.fixed_pause(RATE_LIMIT_STEP * attempt).await;
                continue;
            }
            if !(200..300).contains(&res.status) {
                return Err(CronError::new(format!("toloka status {}", res.status)));
            }
            return Ok(res.text());
        }
        Err(CronError::new("toloka: max retries exceeded"))
    }

    /// `downloadMagnet`: magnet из `.torrent`. Негодный файл — пустая строка.
    async fn download_magnet(&self, download_id: &str, cookie: &str) -> Result<String, CronError> {
        if download_id.trim().is_empty() {
            return Ok(String::new());
        }
        let url = format!(
            "{}/download.php?id={}",
            self.host(),
            gourl::query_escape(download_id.as_bytes())
        );
        let ts = self.settings();
        let mut cookie = cookie.to_string();
        for attempt in 1..=3u32 {
            let res = self
                .ctx
                .fetcher
                .get_ext(&url, &ts, &cookie, "")
                .await
                .map_err(|e| CronError::new(e.to_string()))?;
            cookie = self.apply_set_cookie(&res.set_cookies(), &cookie);
            if res.status == 429 && attempt < 3 {
                self.ctx.fixed_pause(RATE_LIMIT_STEP * attempt).await;
                continue;
            }
            if !(200..300).contains(&res.status) {
                return Err(CronError::new(format!(
                    "toloka download status {}",
                    res.status
                )));
            }
            return Ok(crate::torrent::torrent_to_magnet_no_trackers(&res.body).unwrap_or_default());
        }
        Err(CronError::new("toloka download: max retries"))
    }

    fn log_session_rejection(&self, cat: &str, page: i64) {
        let (cookie, ua) = {
            let s = self.lock_session();
            (s.cookie.clone(), s.login_ua.clone())
        };
        tracing::info!(
            "toloka: cat={cat} page={page} — session we sent: cookies=[{}] sid={} loginUA={ua:?}",
            cookie_names(&[cookie.as_str()]),
            sid_fingerprint(&cookie)
        );
    }

    /// `parsePage`: страница раздела. Форма входа — отказ сессии: до трёх
    /// подряд это ошибка страницы, третий — сброс сессии и отказ авторизации.
    /// Страница не на украинском (ошибка сайта, техработы) — пустая.
    pub async fn parse_page(&self, cat: &str, page: i64) -> Result<Vec<Item>, CronError> {
        self.ensure_cookie().await?;
        let body = self.fetch_page_html(cat, page).await?;
        if body.is_empty() {
            // Не пустой список: пустое тело — неудачный запрос, иначе цикл
            // засчитал бы страницу пройденной.
            return Err(CronError::new(format!(
                "toloka: cat={cat} page={page} returned an empty body"
            )));
        }
        if looks_like_login_form(&body) {
            let n = {
                let mut s = self.lock_session();
                s.session_rejects += 1;
                s.session_rejects
            };
            self.log_session_rejection(cat, page);
            if n < SESSION_REFUSALS_BEFORE_RELOGIN {
                tracing::info!(
                    "toloka: cat={cat} page={page} served the login form ({n}/{SESSION_REFUSALS_BEFORE_RELOGIN} in a row) — skipping the page, keeping the session"
                );
                return Err(CronError::new(format!(
                    "toloka: cat={cat} page={page} served the login form"
                )));
            }
            tracing::info!(
                "toloka: cat={cat} page={page} served the login form {n} times in a row — dropping the session"
            );
            self.invalidate_cookie();
            return Err(CronError::not_authorized(format!(
                "toloka: {n} pages in a row served the login form, so the session is treated as dead; the cause is not established"
            )));
        }
        if !body.contains(r#"<html lang="uk""#) {
            // Ни формы входа, ни раздела: сессия, может быть, жива.
            tracing::info!(
                "toloka: cat={cat} page={page} unexpected body (bodyLen={}, not login form, not uk forum)",
                body.len()
            );
            return Ok(Vec::new());
        }
        // Разобранная страница — сессия жива, отказы считаются заново.
        self.lock_session().session_rejects = 0;
        Ok(parse_page_html(&self.host(), cat, &body))
    }

    /// `saveTorrents`: раздачи страницы в базу. `.torrent` качается с кукой,
    /// взятой до первого из них, как в Go: свежий sid каждого ответа уходит
    /// в сессию, но не в следующий `.torrent` той же страницы.
    async fn save(&self, items: Vec<Item>) -> Result<Saved, CronError> {
        let cfg = self.ctx.config();
        let ts = self.settings();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && ts.log,
        );
        let mut n = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        let cookie = self.ensure_cookie().await?;
        for item in items {
            let mut incoming = item.torrent;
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
                let b = tokio::task::spawn_blocking(move || db.open_draft(&k))
                    .await
                    .map_err(|e| CronError::new(e.to_string()))?
                    .map_err(|e| CronError::new(e.to_string()))?;
                buckets.insert(key.clone(), b);
            }
            let url = as_string(incoming.get("url")).into_owned();
            if url.trim().is_empty() {
                n.skipped += 1;
                continue;
            }
            let (exists, existing) = match buckets[&key].get(&url) {
                Some(t) => (true, t.clone()),
                None => (false, None),
            };
            let field = |t: &Option<Arc<Torrent>>, k: &str| {
                t.as_ref()
                    .map(|t| as_string(t.get(k)).trim().to_string())
                    .unwrap_or_default()
            };
            let need_magnet = as_string(incoming.get("magnet")).trim().is_empty()
                && (!exists
                    || field(&existing, "title") != as_string(incoming.get("title")).trim()
                    || field(&existing, "magnet").is_empty());
            if need_magnet {
                self.ctx.fixed_pause(MAGNET_PAUSE).await;
                match self.download_magnet(&item.download_id, &cookie).await {
                    Ok(m) if !m.trim().is_empty() => {
                        incoming.insert("magnet".into(), m.into());
                    }
                    _ => {
                        n.failed += 1;
                        continue;
                    }
                }
            }
            let had_record = existing.is_some();
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            let bucket = buckets.get_mut(&key).expect("bucket");
            if !r.changed {
                // Как в Go: запись в бакете меняется на месте.
                if had_record && let Some(t) = r.torrent {
                    bucket.insert(url, Some(t));
                }
                n.skipped += 1;
                continue;
            }
            changed.insert(key, file_time(r.torrent.as_deref()));
            bucket.insert(url.clone(), r.torrent);
            let title = as_string(incoming.get("title"));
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

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    fn save_current_tasks(&self) -> Result<(), CronError> {
        let tasks = self.lock_tasks();
        self.save_tasks(&tasks)
    }

    /// `Parse`: страница `page` восьми разделов. Ошибка любой страницы
    /// останавливает прогон.
    pub async fn parse(&self, page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            tracing::info!("toloka: parse skipped — another run is still going");
            return Ok(ParseResult::with_status("work"));
        };
        self.reset_session_rejects();
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        let ts = self.settings();
        if ts.host.trim().is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }
        let mut res = ParseResult::with_status("ok");
        let mut per_category = BTreeMap::new();
        for (i, cat) in PARSE_CATS.iter().enumerate() {
            if i > 0 {
                if ts.parse_delay > 0 {
                    self.ctx.delay(ts.parse_delay).await;
                } else {
                    self.ctx.fixed_pause(CATEGORY_PAUSE).await;
                }
            }
            let items = match self.parse_page(cat, page).await {
                Ok(items) => items,
                Err(e) => {
                    res.status = status_for_error(&e).into();
                    res.by_category = Some(Box::new(per_category));
                    return Err((res, e));
                }
            };
            res.fetched += items.len();
            per_category.insert((*cat).to_string(), items.len());
            if items.is_empty() {
                continue;
            }
            let n = items.len();
            match self.save(items).await {
                Ok(s) => {
                    res.add(s);
                    tracing::info!(
                        "toloka: cat={cat} fetched={n} added={} skipped={} failed={}",
                        s.added,
                        s.skipped,
                        s.failed
                    );
                }
                Err(e) => {
                    res.status = status_for_error(&e).into();
                    res.by_category = Some(Box::new(per_category));
                    return Err((res, e));
                }
            }
        }
        res.by_category = Some(Box::new(per_category));
        tracing::info!(
            "toloka: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `UpdateTasksParse`: страницы 0..последняя из пейджера 22 разделов.
    /// Раздел, который не скачался, пропускается; форма входа здесь не
    /// проверяется, как в Go (пейджера на ней нет, задачи не урезаются).
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        if let Err(e) = self.ensure_cookie().await {
            let _ = self.save_current_tasks();
            return Err(e);
        }
        for cat in TASK_CATS {
            let body = match self.fetch_page_html(cat, 0).await {
                Ok(body) if !body.is_empty() => body,
                _ => continue,
            };
            let max_page = MAX_PAGES
                .captures(&body)
                .and_then(|c| c.get(1))
                .map_or(0, |m| atoi(m.as_str().trim()));
            let mut tasks = self.lock_tasks();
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
                    "toloka: updatetasksparse cat={cat} maxPage={max_page} pruned={pruned} remaining={}",
                    merged.len()
                );
            }
            tasks.insert(cat.to_string(), merged);
        }
        let tasks = self.lock_tasks();
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    /// Итог страницы в цикле. Неудача тратит её бюджет; успех ещё ставит
    /// сегодняшнюю полночь в Asia/Jerusalem.
    fn settle(&self, cycle_state: &Cycle, cat: &str, page: i64, ok: bool) {
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for task in list.iter_mut().filter(|t| t.page == page) {
                if cycle::note_attempt(TRACKER, task, Some(cycle_state), ok) && ok {
                    task.mark_today_in(&self.zone);
                }
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    /// `markTask`: страница пройдена сегодня; нет её в задачах — добавить.
    fn mark_task(&self, cat: &str, page: i64) {
        let mut tasks = self.lock_tasks();
        let list = tasks.entry(cat.to_string()).or_default();
        if let Some(t) = list.iter_mut().find(|t| t.page == page) {
            t.mark_today_in(&self.zone);
            return;
        }
        let mut t = Task::new(page);
        t.mark_today_in(&self.zone);
        list.push(t);
        list.sort_by_key(|t| t.page);
    }

    /// `ParseAllTask`: все страницы текущего цикла. Отказ авторизации
    /// останавливает обход: остальные страницы откажут так же.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            tracing::info!("toloka: parsealltask skipped — another run is still going");
            return Ok("work".into());
        };
        let empty = self.lock_tasks().is_empty();
        self.reset_session_rejects();
        if empty {
            tracing::info!("toloka: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }
        let total_pages: usize = self.lock_tasks().values().map(Vec::len).sum();
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let (cycle_state, pending_at_start, cycle_total, snapshot) = {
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
        let delay = self.settings().parse_delay;
        let (mut processed, mut errs, mut skipped) = (0, 0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &snapshot {
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle_state)) {
                    skipped += 1;
                    continue;
                }
                self.ctx.delay(delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) if e.not_authorized => {
                        tracing::info!(
                            "toloka: parsealltask cat={cat} page={} — stopping the sweep: {e}",
                            task.page
                        );
                        let _ = self.save_current_tasks();
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "toloka: parsealltask cat={cat} page={} error: {e}",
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
                        "toloka: parsealltask cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    self.settle(&cycle_state, cat, task.page, true);
                    continue;
                }
                let n = items.len();
                let s = match self.save(items).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::info!(
                            "toloka: parsealltask cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "toloka: parsealltask cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    s.added,
                    s.skipped,
                    s.failed
                );
                self.settle(&cycle_state, cat, task.page, true);
                self.save_current_tasks()?;
            }
        }
        let pending_left = cycle::count_pending(&mut self.lock_tasks(), &cycle_state);
        tracing::info!(
            "toloka: parsealltask done processed={processed}/{total_pages} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            sum.fetched,
            sum.added,
            sum.updated,
            skipped + sum.skipped,
            sum.failed
        );
        tracing::info!(
            "toloka: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{cycle_total}",
            cycle_state.cycle_id
        );
        Ok("ok".into())
    }

    /// `ParseLatest`: первые `pages` страниц каждого раздела задач (5 по
    /// умолчанию). Ответ — строки «раздел - страница» непустых страниц.
    pub async fn parse_latest(&self, pages: i64) -> Result<String, CronError> {
        let Some(_latest) = RunFlag::try_take(&self.latest) else {
            return Ok("work".into());
        };
        self.reset_session_rejects();
        let pages = if pages <= 0 { 5 } else { pages };
        if self.lock_tasks().is_empty() {
            self.update_tasks_parse().await?;
        }
        let snapshot = self.lock_tasks().clone();
        let delay = self.settings().parse_delay;
        let mut lines = Vec::new();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &snapshot {
            let mut list = list.clone();
            list.sort_by_key(|t| t.page);
            list.truncate(usize::try_from(pages).unwrap_or(usize::MAX));
            for task in &list {
                self.ctx.delay(delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) if e.not_authorized => {
                        tracing::info!(
                            "toloka: parselatest cat={cat} page={} — stopping: {e}",
                            task.page
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "toloka: parselatest cat={cat} page={} error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "toloka: parselatest cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    self.mark_task(cat, task.page);
                    let _ = self.save_current_tasks();
                    continue;
                }
                let n = items.len();
                let s = match self.save(items).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::info!(
                            "toloka: parselatest cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "toloka: parselatest cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    s.added,
                    s.skipped,
                    s.failed
                );
                self.mark_task(cat, task.page);
                self.save_current_tasks()?;
                lines.push(format!("{cat} - {}", task.page));
            }
        }
        tracing::info!(
            "toloka: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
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

/// `statusForError`: отказ авторизации — `work_login`, остальное — `error`.
fn status_for_error(e: &CronError) -> &'static str {
    if e.not_authorized {
        STATUS_WORK_LOGIN
    } else {
        "error"
    }
}

/// `time.Duration.Round(time.Second)`: половина секунды — вверх.
fn round_to_second(d: Duration) -> Duration {
    let nanos = d.as_nanos() + 500_000_000;
    Duration::from_secs(u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX))
}

/// `url.Values.Encode` формы входа: ключи по алфавиту.
pub fn encode_login_form(user: &str, pass: &str) -> String {
    [
        ("autologin", "on"),
        ("login", "Вхід"),
        ("password", pass),
        ("redirect", "index.php?"),
        ("ssl", "on"),
        ("username", user),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", gourl::query_escape(v.as_bytes())))
    .collect::<Vec<_>>()
    .join("&")
}

/// `looksLikeTolokaLoginForm`: форма, которая уходит на `login.php`, с
/// полями `username` и `password`. На странице раздела такого нет.
pub fn looks_like_login_form(body: &str) -> bool {
    if !body.contains(r#"action="login.php""#) && !body.contains("action='login.php'") {
        return false;
    }
    body.contains(r#"name="username""#) && body.contains(r#"name="password""#)
}

/// `sidFingerprint`: три байта SHA-256 от `toloka_sid` — чтобы сравнивать
/// строки лога, не печатая саму сессию.
pub fn sid_fingerprint(cookie: &str) -> String {
    let sid = cookie
        .split(';')
        .find_map(|part| part.trim().strip_prefix("toloka_sid="));
    match sid {
        Some(sid) if !sid.is_empty() => Sha256::digest(sid.as_bytes())[..3]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        _ => "none".into(),
    }
}

/// `fileTime`: время записи бакета — `updateTime` или `createTime` раздачи,
/// иначе «сейчас».
fn file_time(t: Option<&Torrent>) -> GoTime {
    for key in ["updateTime", "createTime"] {
        let s = t
            .map(|t| as_string(t.get(key)).trim().to_string())
            .unwrap_or_default();
        if s.is_empty() {
            continue;
        }
        if let Some(t) = gotime::parse_rfc3339_strict(&s) {
            return t;
        }
        for sep in ['T', ' '] {
            if let Some(t) = naive_utc(&s, sep) {
                return t;
            }
        }
    }
    GoTime::now()
}

/// Раскладки Go `2006-01-02T15:04:05` и `2006-01-02 15:04:05` в UTC (дробь
/// секунд при разборе допустима).
fn naive_utc(s: &str, sep: char) -> Option<GoTime> {
    let b = s.as_bytes();
    let shape = b.len() >= 19
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == sep as u8
        && b[13] == b':'
        && b[16] == b':'
        && (b.len() == 19
            || (b[19] == b'.' && b.len() > 20 && b[20..].iter().all(u8::is_ascii_digit)));
    if !shape {
        return None;
    }
    let dt: jiff::civil::DateTime = s.replacen(sep, "T", 1).parse().ok()?;
    let ts = dt.to_zoned_datetime(TimeZone::UTC).ok()?.timestamp();
    Some(GoTime::from_unix(
        ts.as_second(),
        i64::from(ts.subsec_nanosecond()),
    ))
}

/// `strconv.Atoi` для цифр: пусто — 0, переполнение — предел.
fn atoi(digits: &str) -> i64 {
    if digits.is_empty() {
        return 0;
    }
    digits.parse().unwrap_or(i64::MAX)
}

/// `cleanText`: сущности HTML, NBSP — пробел, пробелы схлопнуты.
fn clean_text(s: &str) -> String {
    let s = html_unescape(s.trim());
    let s = s
        .replace('\u{a0}', " ")
        .replace("&nbsp;", " ")
        .replace("&#160;", " ");
    CLEAN_SPACE.replace_all(&s, " ").trim().to_string()
}

/// `matchDecode`.
fn match_decode(re: &Regex, s: &str) -> String {
    re.captures(s)
        .and_then(|c| c.get(1))
        .map_or_else(String::new, |m| clean_text(m.as_str()).trim().to_string())
}

/// `replaceBadNames`.
pub fn replace_bad_names(s: &str) -> String {
    let s = s
        .replace("&nbsp;", " ")
        .replace("&#160;", " ")
        .replace('\u{a0}', " ")
        .replace('Ё', "Е")
        .replace('ё', "е");
    CLEAN_SPACE.replace_all(&s, " ").trim().to_string()
}

/// Дата строки `2006.01.02 15:04` в UTC; `None` — Go её не разобрал бы или
/// получил бы нулевое время.
fn parse_list_time(raw: &str) -> Option<GoTime> {
    let b = raw.as_bytes();
    if b.len() != 16 || b[4] != b'.' || b[7] != b'.' || b[10] != b' ' || b[13] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = raw.get(r)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let (y, m, d, h, mi) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
    );
    if !(1..=12).contains(&m) || h > 23 || mi > 59 || d < 1 {
        return None;
    }
    let last = jiff::civil::Date::new(i16::try_from(y).ok()?, m as i8, 1)
        .ok()?
        .days_in_month();
    if d > i64::from(last) {
        return None;
    }
    let t = crate::godate::date(y, m, d, h, mi, &TimeZone::UTC)?;
    (!t.is_zero()).then_some(t)
}

/// `parsePageHTML`: строки списка (`</tr>`) с датой, адресом, названием,
/// сидами, личами, размером и номером `.torrent`.
pub fn parse_page_html(host: &str, cat: &str, body: &str) -> Vec<Item> {
    let body = replace_bad_names(body);
    let now = gotime::format_rfc3339_nano(GoTime::now());
    let mut out = Vec::new();
    for row in body.split("</tr>").skip(1) {
        if row.trim().is_empty() || FUNDRAISER.is_match(row) {
            continue;
        }
        let create_raw = match_decode(&CREATE_TIME, row).replace('-', ".");
        let Some(create_time) = parse_list_time(&create_raw) else {
            continue;
        };
        let url_path = match_decode(&TOPIC_URL, row);
        let title = match_decode(&TITLE, row);
        let sid_raw = match_decode(&SID, row);
        let pir_raw = match_decode(&PIR, row);
        let size_name = match_decode(&SIZE_NAME, row).replace("&nbsp;", " ");
        let download_id = match_decode(&DOWNLOAD_ID, row);
        if url_path.is_empty()
            || title.is_empty()
            || sid_raw.is_empty()
            || pir_raw.is_empty()
            || size_name.trim().is_empty()
            || size_name == "0 B"
            || download_id.is_empty()
        {
            continue;
        }
        let (mut name, original, relased) = parse_title(cat, &title);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        let types = types_for_category(cat);
        if types.is_empty() || name.trim().is_empty() {
            continue;
        }
        let torrent = TorrentRecord {
            tracker_name: TRACKER.into(),
            types: types.iter().map(|t| (*t).to_string()).collect(),
            url: format!("{host}/{}", url_path.trim_start_matches('/')),
            title: title.clone(),
            sid: atoi(&sid_raw),
            pir: atoi(&pir_raw),
            size_name: size_name.trim().to_string(),
            create_time: gotime::format_rfc3339_nano(create_time),
            update_time: now.clone(),
            name: name.trim().to_string(),
            original_name: original.trim().to_string(),
            relased,
            search_name: search_name(&name),
            search_orig: search_name(first_non_empty(&[&original, &name])),
            ..TorrentRecord::default()
        }
        .to_map();
        out.push(Item {
            torrent,
            download_id,
        });
    }
    out
}

/// `parseTitle`: имя, оригинальное имя и год по правилам фильмов или
/// сериалов раздела.
pub fn parse_title(cat: &str, title: &str) -> (String, String, i64) {
    let groups = |re: &Regex| -> Option<Vec<String>> {
        re.captures(title).map(|c| {
            c.iter()
                .map(|m| m.map_or_else(String::new, |m| m.as_str().to_string()))
                .collect()
        })
    };
    let year = |s: &str| atoi_signed(s.trim());
    let (mut name, mut original, mut relased) = (String::new(), String::new(), 0);
    let mut set = |n: &str, o: &str, y: &str| {
        name = n.trim().to_string();
        original = o.trim().to_string();
        if relased == 0 {
            relased = year(y);
        }
    };
    if is_movie_cat(cat) {
        if let Some(g) = groups(&MOVIE_MAIN) {
            set(&g[1], &g[2], &g[3]);
        } else if let Some(g) = groups(&MOVIE_SHORT) {
            set(&g[1], &g[2], &g[3]);
        } else if let Some(g) = groups(&MOVIE_SERIES) {
            set(&g[1], "", &g[2]);
        } else if let Some(g) = groups(&MOVIE_SINGLE) {
            set(&g[1], "", &g[2]);
        }
    } else if is_serial_cat(cat) {
        if let Some(g) = groups(&SERIAL_LONG) {
            set(&g[1], &g[2], &g[3]);
        } else if let Some(g) = groups(&SERIAL_BASIC) {
            set(&g[1], &g[2], &g[3]);
        } else if let Some(g) = groups(&SERIAL_BRACKET) {
            set(&g[1], &g[4], &g[5]);
        } else if let Some(g) = groups(&SERIAL_SLASH) {
            set(&g[1], &g[2], &g[3]);
        } else if let Some(g) = groups(&SERIAL_TRI) {
            set(&g[1], &g[2], &g[3]);
        } else if let Some(g) = groups(&SERIAL_RUS_ONLY) {
            set(&g[1], "", &g[2]);
        }
    }
    (
        name.trim().to_string(),
        original.trim().to_string(),
        relased,
    )
}

/// `strconv.Atoi` с ошибкой — 0 (год в названии — четыре цифры).
fn atoi_signed(s: &str) -> i64 {
    s.parse().unwrap_or(0)
}

/// `typesForCategory`. Раздел 140 (документальное HD) — отличие от Go: у Go
/// типов у него нет, и все строки раздела, который обходят задачи,
/// пропускаются. Типы и правила названий фильмов — как в C# (`b43fc81`).
pub fn types_for_category(cat: &str) -> &'static [&'static str] {
    match cat {
        "16" | "96" | "42" => &["movie"],
        "19" | "139" | "84" => &["multfilm"],
        "32" | "173" | "124" => &["serial"],
        "174" | "44" | "125" => &["multserial"],
        "226" | "227" | "228" | "229" | "230" | "12" | "131" | "140" => {
            &["docuserial", "documovie"]
        }
        "127" => &["anime"],
        "132" => &["tvshow"],
        _ => &[],
    }
}

fn is_movie_cat(cat: &str) -> bool {
    matches!(
        cat,
        "16" | "96" | "19" | "139" | "12" | "131" | "84" | "42" | "140"
    )
}

fn is_serial_cat(cat: &str) -> bool {
    matches!(
        cat,
        "32" | "173"
            | "174"
            | "44"
            | "230"
            | "226"
            | "227"
            | "228"
            | "229"
            | "127"
            | "124"
            | "125"
            | "132"
    )
}

/// `fallbackName`: название до первой `[`, `/`, `(` или `|`.
pub fn fallback_name(title: &str) -> String {
    FIRST_NAME_PART
        .splitn(title, 2)
        .next()
        .unwrap_or(title)
        .trim()
        .to_string()
}

#[cfg(test)]
#[path = "toloka_tests.rs"]
mod tests;
