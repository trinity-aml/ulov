//! nnmclub.to — порт `cron/nnmclub` из jacred-go.
//!
//! - Портал (`/forum/portal.php?c=<раздел>`) открыт гостям целиком, вместе с
//!   magnet, поэтому вход необязателен: без логина в конфиге парсер работает
//!   гостем, а неудачный вход только пишется в лог.
//! - Гостевая страница не отбрасывается ([`Parser::logged_out`] —
//!   двусторонняя проверка): кука сбрасывается, вход повторяется, страница
//!   запрашивается ещё раз, а если не вышло — читается гостевая. Повторный
//!   вход ограничен окном восстановления ([`LoginGate::begin_recovery`]).
//! - Вход — через браузер: страница входа за анти-ботом и с виджетом
//!   Turnstile, браузер (`solve_for_login`) отдаёт куки, UA, форму и токен, а
//!   саму форму отправляет обычный клиент: поле `login` — байты CP1251,
//!   браузер их испортил бы.
//! - Страница с ответом про «500 страниц портала» (тема `t=1626984`) — это
//!   ограничение частоты: страница — ошибка (повтор в следующий раз), а
//!   следующие 4 запроса ждут лишние 30 с.
//!
//! Отличия от Go:
//! - Форма входа уходит через общий [`Fetcher`](ulov_fetch::Fetcher) (отпечаток
//!   Chrome, прокси трекера), а не отдельным `http.Client` с TLS-отпечатком Go.
//!   Куки и UA — те же, что отдал браузер.
//! - В тексте ответа на вход и формы входа, которые пишутся в лог, значения
//!   `sid=` скрыты: phpBB вписывает сессию в ссылки.
//! - Разделы в `parsealltask` и `parselatest` обходятся по номеру; в Go это
//!   обход карты.
//! - `updatetasksparse` не держит замок задач, пока качает корни разделов.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, cookie_names, decode_cp1251, domain_from_host, merge_cookies};
use ulov_filedb::gostr;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, gourl, search_name};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::logingate::LoginGate;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, go_replace, html_unescape};
use crate::{CronError, Ctx, ParseResult, RunFlag};

pub const TRACKER: &str = "nnmclub";

/// Есть на любой странице трекера, гостевой тоже.
const VALID_MARKER: &str = "NNM-Club</title>";

/// Ссылка на тему «Почему на Портале мне доступно только 500 страниц»: её
/// сервер отдаёт вместо списка, когда запросов слишком много.
const RATE_LIMIT_MARKER: &str = "viewtopic.php?t=1626984";

/// Сколько запросов после ограничения частоты ждут лишнее.
const RATE_LIMIT_BACKOFF_COUNT: u32 = 4;

/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// `start` портала не больше 10000, по 25 раздач на страницу: дальше 400-й
/// страницы всегда пусто.
const MAX_PAGE: i64 = 400;

/// UA, если браузер своего не назвал.
const FALLBACK_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";

/// `login=Вход` в CP1251: страница входа в этой кодировке.
const LOGIN_SUBMIT_CP1251: [u8; 4] = [0xc2, 0xf5, 0xee, 0xe4];

/// Разделы, в порядке исходника Go (в нём же их обходит `parse`).
pub const CATEGORIES: [&str; 10] = ["10", "13", "6", "4", "3", "22", "23", "1", "7", "11"];

static INLINE_HREF: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<a href="[^"]+">([0-9]+)</a>[^<\n\r]+<a href="[^"]+">След\.</a>"#));
static INLINE_MAGNET: LazyLock<Regex> = LazyLock::new(|| re(r#""(magnet:[^"]+)""#));
static CLEANUP_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[\n\r\t\x{00A0} ]+"));
static INLINE_YEAR: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\|]+) \([^\)]+\) \(([0-9]{4})(-[0-9]{4})?\)"));
static INLINE_YEAR_2: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)"));
static INLINE_YEAR_3: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(\|]+) \(([0-9]{4})\)"));
static DATE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?is)\|\s*([0-9]+ [^ ]+ [0-9]{4} [0-9:]+)</span>\s*\|\s*<span class="tit""#)
});
static URL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<a class="pgenmed" href="(viewtopic\.php[^"]+)""#));
static TITLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)>([^<]+)</a></h2></td>"));
static SEED: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)title="Раздающих">&nbsp;([0-9]+)</span>"#));
static LEECH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)title="Качают">&nbsp;([0-9]+)</span>"#));
static SIZE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<span class="pcomm bold">([^<]+)</span>"#));
static PAGE_BODY_TRIM: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?is)<td valign="top" width="[0-9]+%">(.*)<div class="paginport nav">"#)
});
static FIRST_NAME_PART: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|/|\(|\|)"));
static HIDDEN_INPUT: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<input\b[^>]*\btype\s*=\s*["']hidden["'][^>]*>"#));
static HIDDEN_ATTR: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)\b(name|value)\s*=\s*["']([^"']*)["']"#));
static SID_VALUE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(sid=)[0-9a-z]+"));

/// Шаблоны `parseTitle`: (выражение, группа имени, группа оригинала или
/// `None`, группа года).
type TitleRule = (LazyLock<Regex>, usize, Option<usize>, usize);

macro_rules! rule {
    ($p:literal, $n:expr, $o:expr, $y:expr) => {
        (LazyLock::new(|| re($p)), $n, $o, $y)
    };
}

/// Фильмы, документалистика, «наше кино» (10, 6, 3, 22, 23, 11).
static MOVIE_RULES: [TitleRule; 5] = [
    rule!(
        r"^([^/\(\|]+) \([^\)]+\) / [^/\(\|]+ / ([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)",
        1,
        Some(2),
        3
    ),
    rule!(
        r"^([^/\(\|]+) / [^/\(\|]+ / [^/\(\|]+ / ([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)",
        1,
        Some(2),
        3
    ),
    rule!(
        r"^([^/\(\|]+) / [^/\(\|]+ / ([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)",
        1,
        Some(2),
        3
    ),
    rule!(
        r"^([^/\(\|]+) \([^\)]+\) / ([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)",
        1,
        Some(2),
        3
    ),
    rule!(
        r"^([^/\(\|]+) / ([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)",
        1,
        Some(2),
        3
    ),
];

/// Сериалы (4).
static SERIAL_RULES: [TitleRule; 1] = [rule!(
    r"^([^/\(\|]+) / [^/\(\|]+ \(([0-9]{4})(-[0-9]{4})?\)",
    1,
    None,
    2
)];

/// Аниме (1): оригинал слева, перевод справа.
static ANIME_RULES: [TitleRule; 8] = [
    rule!(
        r"^([^/\[\(]+) \([0-9]{4}\) \| ([^/\[\(]+) \([^\)]+\) \[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        3
    ),
    rule!(
        r"^([^/\[\(]+) \([0-9]{4}\) \| ([^/\[\(]+) \[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        3
    ),
    rule!(
        r"^([^/\[\(]+) \| [^/\[\(]+ \| [^/\[\(]+ \| ([^/\[\(]+) (\[(ТВ|TV)-[0-9]+\] )?\[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        5
    ),
    rule!(
        r"^([^/\[\(]+) \| [^/\[\(]+ \| ([^/\[\(]+) \([^\)]+\) (\[(ТВ|TV)-[0-9]+\] )?\[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        5
    ),
    rule!(
        r"^([^/\[\(]+) \| [^/\[\(]+ \| ([^/\[\(]+) (\[(ТВ|TV)-[0-9]+\] )?\[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        5
    ),
    rule!(
        r"^([^/\[\(]+) \| ([^/\[\(]+) (\[(ТВ|TV)-[0-9]+\] )?\[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        5
    ),
    rule!(
        r"^([^/\[\(]+) / [^/\[\(]+ / ([^/\[\(]+) (\[(ТВ|TV)-[0-9]+\] )?\[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        5
    ),
    rule!(
        r"^([^/\[\(]+) / ([^/\[\(]+) (\[(ТВ|TV)-[0-9]+\] )?\[([0-9]{4})(-[0-9]{4})?,",
        2,
        Some(1),
        5
    ),
];

/// Мультфильмы (7).
static CARTOON_RULES: [TitleRule; 2] = [
    rule!(
        r"^([^/\(\|]+) / [^/\(\|]+ / ([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)",
        1,
        Some(2),
        3
    ),
    rule!(
        r"^([^/\(\|]+) / ([^/\(\|]+) \(([0-9]{4})(-[0-9]{4})?\)",
        1,
        Some(2),
        3
    ),
];

/// Месяцы в дате раздачи; порядок — как у Go-шного `strings.NewReplacer`.
const MONTHS: [(&str, &str); 24] = [
    (" января ", ".01."),
    (" февраля ", ".02."),
    (" марта ", ".03."),
    (" апреля ", ".04."),
    (" мая ", ".05."),
    (" июня ", ".06."),
    (" июля ", ".07."),
    (" августа ", ".08."),
    (" сентября ", ".09."),
    (" октября ", ".10."),
    (" ноября ", ".11."),
    (" декабря ", ".12."),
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
];

/// Зона дат в задачах (`time.LoadLocation("Asia/Jerusalem")`; без базы зон
/// Go берёт `time.Local`).
fn task_zone(local: &TimeZone) -> TimeZone {
    TimeZone::get("Asia/Jerusalem").unwrap_or_else(|_| local.clone())
}

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`: `parsealltask` по расписанию раз
    /// в несколько минут иначе шёл бы одновременно с многочасовым полным
    /// обходом, по одной сессии, одному пути входа и одному лимиту трекера.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    /// Кука входа (`dynCookie`); пусто — нет.
    session: Mutex<String>,
    gate: LoginGate,
    zone: TimeZone,
    /// Сколько ещё запросов ждут лишнее после ограничения частоты.
    throttle_remain: Mutex<u32>,
    /// Лишняя пауза после ограничения частоты (30 с; тестам — меньше).
    rate_limit_backoff: Duration,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser::with_windows(ctx, LoginGate::new(TRACKER), Duration::from_secs(30))
    }

    /// Свои окна входа и пауза после ограничения частоты — для тестов.
    pub fn with_windows(ctx: Arc<Ctx>, gate: LoginGate, rate_limit_backoff: Duration) -> Parser {
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        let zone = task_zone(&ctx.local_zone());
        let p = Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            session: Mutex::new(String::new()),
            gate,
            zone,
            throttle_remain: Mutex::new(0),
            rate_limit_backoff,
        };
        // Срока у сохранённой куки нет: протухшую покажет сама страница.
        let (saved, _) = p.ctx.fetcher.sessions().load_auth(&p.domain());
        if !saved.is_empty() {
            *p.lock_session() = saved;
            tracing::info!("nnmclub: loaded saved cookie from disk");
        }
        p
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.nnm_club.clone()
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

    /// `cookie`: кука входа, иначе `cookie` из конфига.
    pub fn cookie(&self) -> String {
        let session = self.lock_session().trim().to_string();
        if !session.is_empty() {
            return session;
        }
        self.settings().cookie.trim().to_string()
    }

    /// `takeLogin`: браузер решает страницу входа (анти-бот, Turnstile) и
    /// отдаёт куки, UA и форму; форму с её скрытыми полями отправляет обычный
    /// клиент. Успех — куки phpBB в ответе.
    async fn take_login(&self) -> Result<(), CronError> {
        let ts = self.settings();
        let host = ts.host.trim_end_matches('/');
        if host.is_empty() || ts.login.u.trim().is_empty() {
            return Err(CronError::new("nnmclub: no host or login configured"));
        }
        tracing::info!("nnmclub: attempting login to {host} as {}", ts.login.u);
        let login_url = format!("{host}/forum/login.php");
        let fetcher = &self.ctx.fetcher;

        // Как в Go: сначала куки сессии браузера (из кэша, а нет — решение
        // челленджа); от них остаётся только UA на случай, если браузер ниже
        // своего не назовёт.
        let (_cached, mut user_agent) = fetcher.get_flare_cookies(&login_url).await;
        if user_agent.trim().is_empty() {
            user_agent = FALLBACK_UA.to_string();
        }
        fetcher.invalidate_session(&login_url);
        let solved = match fetcher.solve_for_login(&login_url).await {
            Ok(s) => s,
            Err(e) => {
                tracing::info!("nnmclub: login form solve error: {e}");
                return Err(CronError::new(e.to_string()));
            }
        };
        if !solved.user_agent.trim().is_empty() {
            user_agent = solved.user_agent.clone();
        }
        let form_html = &solved.body;
        let post_cookie = &solved.cookies;
        tracing::info!(
            "nnmclub: login form solve body={} cookies={} turnstile={}",
            form_html.len(),
            post_cookie.matches('=').count(),
            !solved.turnstile_token.is_empty()
        );

        let hidden = extract_hidden_inputs(form_html);
        if hidden.contains_key("creation_time") {
            tracing::info!("nnmclub: form CSRF tokens present (creation_time + form_token)");
        }
        let has_turnstile = form_html.contains("cf-turnstile")
            || form_html.contains("challenges.cloudflare.com/turnstile");
        if has_turnstile && solved.turnstile_token.is_empty() {
            tracing::info!(
                "nnmclub: Turnstile widget detected but no token captured — interactive challenge cannot be auto-solved. Paste a fresh browser cookie into init.yaml NNMClub.Cookie or solve manually."
            );
            return Err(CronError::new(
                "nnmclub: turnstile interactive challenge required",
            ));
        }
        if !form_html.contains(r#"name="username""#) && !form_html.contains("name='username'") {
            tracing::info!(
                "nnmclub: login form HTML missing username field — anti-bot soft-block? body-peek: {}",
                peek(&form_html.replace('\n', " "), 300)
            );
        }

        // url.Values.Encode: ключи по алфавиту.
        let mut form: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        form.insert("username", ts.login.u.as_bytes().to_vec());
        form.insert("password", ts.login.p.as_bytes().to_vec());
        form.insert("autologin", b"on".to_vec());
        form.insert(
            "redirect",
            hidden
                .get("redirect")
                .map(|v| v.as_bytes().to_vec())
                .unwrap_or_default(),
        );
        for name in ["creation_time", "form_token"] {
            if let Some(v) = hidden.get(name) {
                form.insert(name, v.as_bytes().to_vec());
            }
        }
        if !solved.turnstile_token.is_empty() {
            form.insert(
                "cf-turnstile-response",
                solved.turnstile_token.as_bytes().to_vec(),
            );
        }
        form.insert("login", LOGIN_SUBMIT_CP1251.to_vec());
        let body = form
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    gourl::query_escape(k.as_bytes()),
                    gourl::query_escape(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&");

        let mut post_ts = ts.clone();
        post_ts.cookie = String::new();
        let opts = FetchOptions {
            method: "POST".into(),
            body: body.into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            extra_cookie: post_cookie.clone(),
            user_agent,
            extra_headers: vec![
                ("Referer".into(), login_url.clone()),
                ("Origin".into(), host.to_string()),
            ],
            no_redirect: true,
        };
        let res = match fetcher.request(&login_url, &post_ts, opts).await {
            Ok(r) => r,
            Err(e) => {
                tracing::info!("nnmclub: login error: {e}");
                return Err(CronError::new(e.to_string()));
            }
        };
        let head = &res.body[..res.body.len().min(4096)];
        let body_peek = decode_cp1251(head).replace('\n', " ").replace('\r', "");
        tracing::info!(
            "nnmclub: login response status={} server={:?} cf-ray={:?} ct={:?} len(body)={}",
            res.status,
            res.header("server").unwrap_or_default(),
            res.header("cf-ray").unwrap_or_default(),
            res.header("content-type").unwrap_or_default(),
            res.body.len()
        );
        tracing::info!("nnmclub: login body-peek: {}", peek(&body_peek, 600));

        let auth = res
            .set_cookies()
            .iter()
            .map(|line| line.split(';').next().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        if auth.contains("phpbb2mysql") || auth.contains("sid=") {
            // С куками браузера (cf_clearance): страницы потом идут с этой же
            // строкой, и без них их отбил бы Cloudflare.
            let merged = if post_cookie.trim().is_empty() {
                auth
            } else {
                merge_cookies(post_cookie, &auth)
            };
            *self.lock_session() = merged.clone();
            fetcher.sessions().save_auth(&self.domain(), &merged);
            tracing::info!("nnmclub: login OK");
            return Ok(());
        }
        // Только имена: в таком ответе обычно приходит свежая сессия.
        tracing::info!(
            "nnmclub: login FAILED — cookies set: [{}]",
            cookie_names(&[&auth])
        );
        Err(CronError::not_authorized("nnmclub: login failed"))
    }

    /// `ensureLogin`: входит, если куки нет; можно звать посреди обхода.
    /// Логин не настроен — не ошибка: гостевой режим здесь штатный.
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
            tracing::info!("nnmclub: {e} — continuing as a guest, the portal is public");
        }
    }

    /// `loggedOut`: портал отдан гостю. С двух сторон — ссылки на выход нет, а
    /// форма входа есть: гостевая страница несёт и `NNM-Club</title>`, и все 25
    /// раздач с magnet. Без логина в конфиге проверка выключена.
    pub fn logged_out(&self, body: &str) -> bool {
        if self.settings().login.u.trim().is_empty() {
            return false;
        }
        !body.contains("login.php?logout=") && body.contains(r#"action="login.php""#)
    }

    /// `invalidateCookie`: забыть куку входа в памяти и на диске. Паузу после
    /// отказа не снимает.
    pub fn invalidate_cookie(&self) {
        self.lock_session().clear();
        self.ctx.fetcher.sessions().delete_auth(&self.domain());
    }

    /// `markRateLimited`: следующие 4 запроса ждут лишнее.
    fn mark_rate_limited(&self) {
        *self
            .throttle_remain
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = RATE_LIMIT_BACKOFF_COUNT;
    }

    /// `throttleExtra`: лишняя пауза перед следующим запросом.
    pub fn throttle_extra(&self) -> Duration {
        let mut n = self
            .throttle_remain
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *n == 0 {
            return Duration::ZERO;
        }
        *n -= 1;
        self.rate_limit_backoff
    }

    /// Пауза `parseDelay` плюс лишняя после ограничения частоты.
    async fn pause(&self) {
        let ms = self.settings().parse_delay;
        let extra = i64::try_from(self.throttle_extra().as_millis()).unwrap_or(i64::MAX);
        self.ctx.delay(ms.saturating_add(extra)).await;
    }

    /// Страница с кукой входа (или `cookie` конфига): код ответа и текст.
    async fn download(&self, url: &str) -> Result<(u16, String), CronError> {
        let mut ts = self.settings();
        let c = self.cookie();
        if !c.is_empty() {
            ts.cookie = c;
        }
        let res = self
            .ctx
            .fetcher
            .get(url, &ts)
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        Ok((res.status, decode_cp1251(&res.body)))
    }

    /// `parsePage`: раздачи страницы раздела. Не 2xx, чужая страница и
    /// ограничение частоты — ошибки, а не «пустая страница»: пустую
    /// `parsealltask` засчитал бы пройденной.
    pub async fn parse_page(&self, cat: &str, page: i64) -> Result<Vec<Torrent>, CronError> {
        let url = format!(
            "{}/forum/portal.php?c={cat}&start={}",
            request_host(&self.settings()).trim_end_matches('/'),
            page.wrapping_mul(25)
        );
        let (status, mut body) = self.download(&url).await?;
        if !(200..300).contains(&status) {
            return Err(CronError::new(format!(
                "nnmclub: cat={cat} page={page} answered HTTP {status} ({} bytes)",
                body.len()
            )));
        }
        if !body.contains(VALID_MARKER) {
            return Err(CronError::new(format!(
                "nnmclub: cat={cat} page={page} returned {} bytes that are not an nnmclub page",
                body.len()
            )));
        }
        if self.logged_out(&body) {
            body = self.recover_from_guest_page(&url, cat, page, body).await;
        }
        if body.contains(RATE_LIMIT_MARKER) {
            self.mark_rate_limited();
            return Err(CronError::new(format!(
                "nnmclub: rate-limited (server returned 500-page FAQ for cat={cat} page={page})"
            )));
        }
        let host = self.settings().host;
        Ok(parse_page_html(
            host.trim_end_matches('/'),
            cat,
            &body,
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
        tracing::info!("nnmclub: cat={cat} page={page} served to a guest — re-authenticating");
        self.invalidate_cookie();
        if let Err(e) = self.ensure_login().await {
            tracing::info!(
                "nnmclub: re-login failed ({e}) — parsing the guest page, the portal is public"
            );
            return guest;
        }
        let body = match self.download(url).await {
            Ok((status, b)) if (200..300).contains(&status) && !b.is_empty() => b,
            res => {
                let (status, err) = match res {
                    Ok((s, _)) => (s, "<nil>".to_string()),
                    Err(e) => (0, e.to_string()),
                };
                tracing::info!(
                    "nnmclub: re-fetch of cat={cat} page={page} failed (status={status} err={err}) — parsing the guest page"
                );
                return guest;
            }
        };
        if !body.contains(VALID_MARKER) || self.logged_out(&body) {
            tracing::info!(
                "nnmclub: cat={cat} page={page} still served to a guest after a fresh login — parsing it anyway"
            );
            return guest;
        }
        tracing::info!("nnmclub: re-login recovered cat={cat} page={page}");
        body
    }

    /// `fetchCategoryRoot`: первая страница раздела, по ней считаются страницы.
    async fn fetch_category_root(&self, cat: &str) -> Result<String, CronError> {
        let url = format!(
            "{}/forum/portal.php?c={cat}",
            request_host(&self.settings()).trim_end_matches('/')
        );
        let (status, body) = self.download(&url).await?;
        if !(200..300).contains(&status) {
            return Err(CronError::new(format!("nnmclub status {status}")));
        }
        Ok(body)
    }

    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        let log = self.settings().log;
        self.ctx.save(TRACKER, log, torrents).await
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `Parse`: страница `page` каждого раздела. Ошибка останавливает обход.
    pub async fn parse(&self, page: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        self.login_or_guest().await;

        let mut res = ParseResult::with_status("ok");
        for cat in CATEGORIES {
            let items = match self.parse_page(cat, page).await {
                Ok(v) => v,
                Err(e) => return Err((res, e)),
            };
            let n = items.len();
            res.fetched += n;
            if n == 0 {
                continue;
            }
            let s = match self.save(items).await {
                Ok(s) => s,
                Err(e) => return Err((res, e)),
            };
            res.add(s);
            tracing::info!(
                "nnmclub: cat={cat} fetched={n} added={} skipped={} failed={}",
                s.added,
                s.skipped,
                s.failed
            );
        }
        tracing::info!(
            "nnmclub: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `UpdateTasksParse`: страницы разделов до последней по пейджеру корня
    /// (не дальше 400-й). Страницы за последней убираются. Ошибка запроса
    /// корня — ошибка всей операции; разделы до неё, как в Go, уже обновлены
    /// в памяти, но не записаны.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        self.login_or_guest().await;
        for cat in CATEGORIES {
            let root = self.fetch_category_root(cat).await?;
            let max_page = INLINE_HREF
                .captures(&root)
                .map_or(0, |c| atoi(c[1].trim()))
                .min(MAX_PAGE);
            let mut tasks = self.lock_tasks();
            let mut pages: BTreeMap<i64, Task> = tasks
                .get(cat)
                .into_iter()
                .flatten()
                .filter(|t| t.page <= MAX_PAGE)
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
                    "nnmclub: updatetasksparse cat={cat} maxPage={max_page} pruned={pruned} remaining={}",
                    merged.len()
                );
            }
            tasks.insert(cat.to_string(), merged);
        }
        let tasks = self.lock_tasks();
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
    /// (`force` — все подряд). Вход — после проверки флага занятости.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        let empty = self.lock_tasks().is_empty();
        self.login_or_guest().await;
        if empty {
            tracing::info!("nnmclub: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let (cycle, pending_at_start, total, snapshot) = {
            let mut tasks = self.lock_tasks();
            let zone = &self.zone;
            let (c, pending) =
                cycle::begin_cycle_with(&path, &mut tasks, true, |t| updated_today(t, zone));
            let total = cycle::slots_from_map(&mut tasks).0.len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (c, pending, total, tasks.clone())
        };
        let total_pages: usize = snapshot.values().map(Vec::len).sum();

        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &snapshot {
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle)) {
                    continue;
                }
                self.pause().await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!(
                            "nnmclub: parsealltask cat={cat} page={} error: {e}",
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
                        "nnmclub: parsealltask cat={cat} page={} empty (marking today)",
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
                            "nnmclub: parsealltask cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "nnmclub: parsealltask cat={cat} page={} fetched={n} added={} skipped={} failed={}",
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
            "nnmclub: parsealltask done processed={processed}/{total_pages} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            sum.fetched,
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        tracing::info!(
            "nnmclub: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{total}",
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
        let mut lines = Vec::new();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &mut snapshot {
            list.sort_by_key(|t| t.page);
            for task in list
                .iter()
                .take(usize::try_from(pages).unwrap_or(usize::MAX))
            {
                self.pause().await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!(
                            "nnmclub: parselatest cat={cat} page={} error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "nnmclub: parselatest cat={cat} page={} empty (marking today)",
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
                            "nnmclub: parselatest cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "nnmclub: parselatest cat={cat} page={} fetched={n} added={} skipped={} failed={}",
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
            "nnmclub: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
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

/// `UpdatedToday(loc)`: дата задачи в зоне `loc` — сегодняшняя.
pub fn updated_today(t: &Task, loc: &TimeZone) -> bool {
    let Some(at) = parse_task_time(&t.update_time) else {
        return false;
    };
    let Ok(ts) = jiff::Timestamp::from_nanosecond(at.unix_nanos()) else {
        return false;
    };
    ts.to_zoned_datetime(loc.clone()).date()
        == jiff::Timestamp::now().to_zoned_datetime(loc.clone()).date()
}

/// `parseTaskTime`: `time.Parse` по макетам RFC3339Nano, RFC3339,
/// `2006-01-02T15:04:05` и `2006-01-02`. Время без смещения — UTC (не зона
/// парсера, в отличие от torrentby). Строка не обрезается.
pub fn parse_task_time(v: &str) -> Option<GoTime> {
    if v.trim().is_empty() {
        return None;
    }
    if let Some(t) = gotime::parse_dotnet_time(v) {
        return Some(t);
    }
    let b = v.as_bytes();
    let shape = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .iter()
            .all(|&i| b[i].is_ascii_digit());
    if !shape {
        return None;
    }
    let date: jiff::civil::Date = v.parse().ok()?;
    let ts = date.to_zoned_datetime(TimeZone::UTC).ok()?.timestamp();
    Some(GoTime::from_unix(ts.as_second(), 0))
}

/// `requestHost`: `alias`, если задан, иначе `host`.
fn request_host(ts: &TrackerSettings) -> String {
    if !ts.alias.trim().is_empty() {
        return ts.alias.clone();
    }
    ts.host.clone()
}

/// `replaceBadNames`.
pub fn replace_bad_names(s: &str) -> String {
    s.replace('Ё', "Е").replace('ё', "е")
}

/// Начало строки для лога, не длиннее `max` байт; `sid=` скрыт.
fn peek(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    SID_VALUE.replace_all(&s[..end], "${1}…").into_owned()
}

/// Поле строки: первая группа, разэкранированная, пробелы схлопнуты.
fn find(re: &Regex, row: &str) -> String {
    let Some(m) = re.captures(row).and_then(|c| c.get(1)) else {
        return String::new();
    };
    let s = html_unescape(m.as_str().trim());
    CLEANUP_SPACE.replace_all(&s, " ").trim().to_string()
}

/// `parsePageHTML`: раздачи страницы. `local` — зона, в которой читаются
/// даты списка (`time.Local` у Go).
pub fn parse_page_html(
    host: &str,
    cat: &str,
    body: &str,
    now: GoTime,
    local: &TimeZone,
) -> Vec<Torrent> {
    let mut body = body.replace(['\n', '\r', '\t'], "");
    if let Some(m) = PAGE_BODY_TRIM.captures(&body).and_then(|c| c.get(1)) {
        body = m.as_str().to_string();
    }
    let body = replace_bad_names(&body);
    let mut out = Vec::new();
    for row in body.split(r#"<table width="100%" class="pline">"#).skip(1) {
        let Some(magnet) = INLINE_MAGNET.captures(row).and_then(|c| c.get(1)) else {
            continue;
        };
        let create_time = parse_create_time(&find(&DATE, row), local);
        let url_path = find(&URL, row);
        let title = find(&TITLE, row);
        let sid = find(&SEED, row);
        let pir = find(&LEECH, row);
        let size_name = find(&SIZE, row);
        let Some(create_time) = create_time else {
            continue;
        };
        if [&url_path, &title, &sid, &pir, &size_name]
            .iter()
            .any(|v| v.is_empty())
        {
            continue;
        }
        let (mut name, original, relased) = parse_title(cat, &title, row);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        let types = types_for_category(cat);
        if name.is_empty() || types.is_empty() {
            continue;
        }
        let record = TorrentRecord {
            tracker_name: TRACKER.into(),
            types: types.iter().map(|t| t.to_string()).collect(),
            url: format!(
                "{}/forum/{}",
                host.trim_end_matches('/'),
                url_path.trim_start_matches('/')
            ),
            title: title.clone(),
            sid: atoi(&sid),
            pir: atoi(&pir),
            size_name,
            magnet: magnet.as_str().to_string(),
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

/// `strconv.Atoi` строки цифр с отброшенной ошибкой: переполнение — предел.
fn atoi(digits: &str) -> i64 {
    digits.parse().unwrap_or(i64::MAX)
}

/// `parseCreateTime`: «27 Ноя 2026 06:05:34» — время в зоне `local`
/// (`time.ParseInLocation("02.01.2006 15:04:05", …, time.Local)` после замены
/// месяца на номер).
pub fn parse_create_time(v: &str, local: &TimeZone) -> Option<GoTime> {
    let line = gostr::to_lower(v.trim());
    let line = go_replace(&format!(" {line} "), &MONTHS);
    let (y, mo, d, h, mi, s, ns) = parse_dmy_hms(line.trim())?;
    let t = crate::godate::date(y, mo, d, h, mi, local)?;
    let nanos = t.unix_nanos() + i128::from(s) * 1_000_000_000 + i128::from(ns);
    Some(GoTime::from_unix(
        i64::try_from(nanos.div_euclid(1_000_000_000)).ok()?,
        nanos.rem_euclid(1_000_000_000) as i64,
    ))
}

/// Разбор по макету Go `02.01.2006 15:04:05`: день, месяц, минуты и секунды —
/// ровно две цифры, час — одна или две, год — четыре; пробел макета съедает
/// сколько угодно пробелов; после секунд допустима дробь (`.5`, `,5`);
/// лишний хвост, месяц вне 1–12, день вне месяца, час от 24, минуты и секунды
/// от 60 — ошибка.
#[allow(clippy::type_complexity)]
fn parse_dmy_hms(v: &str) -> Option<(i64, i64, i64, i64, i64, i64, i64)> {
    let b = v.as_bytes();
    let mut i = 0;
    let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    let num = |i: usize, n: usize| -> i64 {
        b[i..i + n]
            .iter()
            .fold(0, |acc, c| acc * 10 + i64::from(c - b'0'))
    };
    let fixed2 = |i: &mut usize| -> Option<i64> {
        if !digit(*i) || !digit(*i + 1) {
            return None;
        }
        let n = num(*i, 2);
        *i += 2;
        Some(n)
    };
    let lit = |i: &mut usize, c: u8| -> Option<()> {
        if b.get(*i) != Some(&c) {
            return None;
        }
        *i += 1;
        Some(())
    };
    let day = fixed2(&mut i)?;
    lit(&mut i, b'.')?;
    let month = fixed2(&mut i)?;
    if !(1..=12).contains(&month) {
        return None;
    }
    lit(&mut i, b'.')?;
    if !(0..4).all(|k| digit(i + k)) {
        return None;
    }
    let year = num(i, 4);
    i += 4;
    if i < b.len() && b[i] != b' ' {
        return None;
    }
    while b.get(i) == Some(&b' ') {
        i += 1;
    }
    if !digit(i) {
        return None;
    }
    let hour = if digit(i + 1) {
        let n = num(i, 2);
        i += 2;
        n
    } else {
        let n = num(i, 1);
        i += 1;
        n
    };
    if hour >= 24 {
        return None;
    }
    lit(&mut i, b':')?;
    let min = fixed2(&mut i)?;
    if min >= 60 {
        return None;
    }
    lit(&mut i, b':')?;
    let sec = fixed2(&mut i)?;
    if sec >= 60 {
        return None;
    }
    let mut nanos = 0;
    if b.len() >= i + 2 && (b[i] == b'.' || b[i] == b',') && digit(i + 1) {
        let mut n = i + 1;
        while digit(n) {
            n += 1;
        }
        let frac = &b[i + 1..n.min(i + 10)];
        nanos = frac.iter().fold(0, |acc, c| acc * 10 + i64::from(c - b'0'))
            * 10_i64.pow(9 - frac.len() as u32);
        i = n;
    }
    if i != b.len() {
        return None;
    }
    let date = jiff::civil::Date::new(i16::try_from(year).ok()?, month as i8, 1).ok()?;
    if day < 1 || day > i64::from(date.days_in_month()) {
        return None;
    }
    Some((year, month, day, hour, min, sec, nanos))
}

fn group(c: &regex::Captures<'_>, i: usize) -> String {
    c.get(i).map_or("", |m| m.as_str()).trim().to_string()
}

/// `strconv.Atoi` после обрезки; ошибка — 0.
fn year(s: &str) -> i64 {
    s.trim().parse().unwrap_or(0)
}

/// `try` из Go-шного `parseTitle`: имя и год обязательны.
fn try_rules(rules: &[TitleRule], title: &str) -> Option<(String, String, i64)> {
    rules.iter().find_map(|(r, ni, oi, yi)| {
        let c = r.captures(title)?;
        let name = group(&c, *ni);
        let y = group(&c, *yi);
        if name.is_empty() || y.is_empty() {
            return None;
        }
        let original = oi.map(|o| group(&c, o)).unwrap_or_default();
        Some((name, original, year(&y)))
    })
}

/// Имя и год из `INLINE_YEAR*`, без оригинала.
fn inline(r: &Regex, title: &str) -> Option<(String, String, i64)> {
    r.captures(title)
        .map(|c| (group(&c, 1), String::new(), year(&group(&c, 2))))
}

/// `parseTitle`: имя, оригинальное имя и год — по правилам раздела. `row` —
/// вся строка: мультфильмы (7) узнаются по «продолжительности» или «мульт» в
/// ней.
pub fn parse_title(cat: &str, title: &str, row: &str) -> (String, String, i64) {
    let found = match cat {
        "10" | "6" | "3" | "22" | "23" | "11" => try_rules(&MOVIE_RULES, title)
            .or_else(|| inline(&INLINE_YEAR, title))
            .or_else(|| inline(&INLINE_YEAR_2, title)),
        "13" => inline(&INLINE_YEAR_3, title),
        "4" => try_rules(&SERIAL_RULES, title).or_else(|| inline(&INLINE_YEAR_2, title)),
        "1" => try_rules(&ANIME_RULES, title),
        "7" => {
            let row = gostr::to_lower(row);
            if !gostr::to_lower(title).contains("pdf")
                && (row.contains("должительность") || row.contains("мульт"))
            {
                try_rules(&CARTOON_RULES, title).or_else(|| inline(&INLINE_YEAR_2, title))
            } else {
                None
            }
        }
        _ => None,
    };
    found.unwrap_or_default()
}

/// `typesForCategory`.
pub fn types_for_category(cat: &str) -> &'static [&'static str] {
    match cat {
        "10" | "13" | "6" | "11" => &["movie"],
        "4" | "3" => &["serial"],
        "22" | "23" => &["docuserial", "documovie"],
        "7" => &["multfilm", "multserial"],
        "1" => &["anime"],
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

/// `extractHiddenInputs`: имя → значение скрытых полей формы (разэкранированы).
pub fn extract_hidden_inputs(html: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for tag in HIDDEN_INPUT.find_iter(html) {
        let (mut name, mut value) = (String::new(), String::new());
        for a in HIDDEN_ATTR.captures_iter(tag.as_str()) {
            match a[1].to_ascii_lowercase().as_str() {
                "name" => name = html_unescape(&a[2]),
                "value" => value = html_unescape(&a[2]),
                _ => {}
            }
        }
        if !name.is_empty() {
            out.insert(name, value);
        }
    }
    out
}

#[cfg(test)]
#[path = "nnmclub_tests.rs"]
mod tests;
