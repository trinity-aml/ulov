//! rutracker.org — порт `cron/rutracker` из jacred-go.
//!
//! - Каталог закрыт: без сессии (`bb_session`) раздел отдаёт форму входа.
//!   Вход обязателен и проверяется до обхода; форма входа на месте списка
//!   посреди обхода — сброс куки, вход и повтор страницы.
//! - Весь сайт, и страница входа тоже, за Cloudflare. Форма входа уходит
//!   обычным клиентом с `cf_clearance` браузера; если Cloudflare откажет и ей
//!   — её отправляет сам браузер ([`Fetcher::post_via_browser`]).
//! - Отказы входа различаются, и пауза у каждого своя: капча — 2 часа,
//!   неверный пароль или форма, отвергнутая самим rutracker, — 15 минут,
//!   Cloudflare — лестница 30 с, 2 мин, 5 мин, 15 мин (сброс после удачного
//!   входа). Каждая попытка входа видна антибрутфорсу rutracker, и частые
//!   попытки сами включают капчу.
//! - В списке нет magnet: он берётся со страницы темы, только для новых
//!   раздач, раздач со сменившимся названием и раздач без magnet.
//! - Челлендж Cloudflare останавливает обход: все следующие страницы
//!   упрутся в него же.
//!
//! Отличия от Go:
//! - Разделы в `parsealltask` и `parselatest` обходятся по номеру как строке;
//!   в Go это обход карты, и порядок строк ответа `parselatest` случаен.
//! - `updatetasksparse` не держит замок задач, пока качает корни разделов;
//!   в Go `parse` в это время ждёт.
//! - Паузы между повторами страницы (5, 10 и 15 с) — `Ctx::fixed_pause`:
//!   тесты их пропускают.
//! - magnet со страницы темы разэкранируется ([`topic_magnet`]). С 2026-12-19
//!   rutracker пишет в ссылку адрес трекера через `&amp;tr=`, Go берёт
//!   атрибут как есть, и клиент видит параметр `amp;tr` без трекера.
//!
//! [`Fetcher::post_via_browser`]: ulov_fetch::Fetcher::post_via_browser

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::json;
use ulov_config::TrackerSettings;
use ulov_fetch::{
    FetchOptions, cookie_names, decode_cp1251, domain_from_host, go_duration, merge_cookies,
};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, gourl, merge_torrent};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{go_replace, html_unescape, strip_tags_and_collapse_spaces};
use crate::{CronError, Ctx, ParserLog, Reply, RunFlag, cron_error_status};

pub const TRACKER: &str = "rutracker";

/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// Сколько живёт кука входа по нашим часам. Сессия на сервере нередко
/// умирает раньше — это показывает форма входа на месте списка.
pub const COOKIE_TTL: Duration = Duration::from_secs(2 * 3600);

/// Пауза после отвергнутого входа.
pub const LOGIN_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Пауза после капчи на форме входа: её снимает только человек, а каждая
/// попытка продлевает блокировку.
pub const LOGIN_CAPTCHA_COOLDOWN: Duration = Duration::from_secs(2 * 3600);

/// Лестница пауз после челленджа Cloudflare на форме входа: отказ бывает
/// случайным (302 на одной попытке, 403 на следующей), поэтому первые шаги
/// короткие, а последний — тот же [`LOGIN_COOLDOWN`].
pub const CF_LOGIN_BACKOFF: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(300),
    LOGIN_COOLDOWN,
];

/// Паузы перед попытками запроса страницы.
const FETCH_DELAYS: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(15),
];

/// Текст `errCFChallenge`.
pub const ERR_CF_CHALLENGE: &str = "rutracker: cloudflare challenge (bypass failed)";

/// Как разбирать названия раздела.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Movie,
    Serial,
    Other,
}

/// Раздел форума: типы его раздач, правила названий и обходит ли его `parse`
/// (`quick`), а не только `parsealltask`.
#[derive(Debug)]
pub struct Category {
    pub id: &'static str,
    pub types: &'static [&'static str],
    pub kind: Kind,
    pub quick: bool,
}

const fn cat(
    id: &'static str,
    types: &'static [&'static str],
    kind: Kind,
    quick: bool,
) -> Category {
    Category {
        id,
        types,
        kind,
        quick,
    }
}

static BY_ID: LazyLock<HashMap<&'static str, &'static Category>> =
    LazyLock::new(|| CATEGORIES.iter().map(|c| (c.id, c)).collect());

/// Раздел по номеру.
pub fn category(id: &str) -> Option<&'static Category> {
    BY_ID.get(id).copied()
}

/// `categoryTypes`.
pub fn category_types(id: &str) -> Vec<String> {
    category(id)
        .map(|c| c.types.iter().map(|t| (*t).to_string()).collect())
        .unwrap_or_default()
}

/// `firstPageCats`: разделы `parse`, в порядке таблицы.
pub fn quick_categories() -> impl Iterator<Item = &'static str> {
    CATEGORIES.iter().filter(|c| c.quick).map(|c| c.id)
}

static ROW_DATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"<p>([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2})</p>"));
static ROW_TOPIC_ID: LazyLock<Regex> = LazyLock::new(|| re(r#"<a id="tt-([0-9]+)""#));
static ROW_TITLE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<a id="tt-[0-9]+"[^>]+>([^\n\r]+)</a>"#));
static ROW_SID: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<span class="seedmed"[^>]*><b>([0-9]+)</b>"#));
static ROW_PIR: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<span class="leechmed"[^>]*><b>([0-9]+)</b>"#));
static ROW_SIZE: LazyLock<Regex> = LazyLock::new(|| re(r#"dl-stub">([^<]+)</a>"#));
static TOPIC_TIME: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<a class="p-link small" href="viewtopic\.php\?t=[^"]+">([^<]+)</a>"#));
static TOPIC_MAGNET: LazyLock<Regex> =
    LazyLock::new(|| re(r#"href="(magnet:[^"]+)" class="(?:med )?magnet-link""#));
static FORUM_PAGES: LazyLock<Regex> = LazyLock::new(|| re(r"Страница <b>1</b> из <b>([0-9]+)</b>"));
static SERIAL_WORDS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(Сезон|Серии)"));
static FIRST_NAME_PART: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|/|\(|\|)"));

/// Капча антибрутфорса на форме входа (`cap_sid` и `cap_code_<32 hex>`).
static LOGIN_CAPTCHA: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)name=["']cap_(?:sid|code_[0-9a-f]+)["']"#));

static MOVIE_TITLES: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        re(r"^([^/\(\[]+) / [^/\(\[]+ / ([^/\(\[]+) \([^\)]+\) \[([0-9]+), "),
        re(r"^([^/\(\[]+) / ([^/\(\[]+) \([^\)]+\) \[([0-9]+), "),
        re(r"^([^/\(\[]+) \([^\)]+\) \[([0-9]+), "),
    ]
});
static SERIAL_TITLES: LazyLock<[Regex; 7]> = LazyLock::new(|| {
    [
        re(
            r"^([^/\(\[]+) / [^/\(\[]+ / [^/\(\[]+ / ([^/\(\[]+) / Сезон: [^/]+ / [^\(\[]+ \([^\)]+\) \[([0-9]+)(,|-)",
        ),
        re(
            r"^([^/\(\[]+) / [^/\(\[]+ / ([^/\(\[]+) / Сезон: [^/]+ / [^\(\[]+ \([^\)]+\) \[([0-9]+)(,|-)",
        ),
        re(r"^([^/\(\[]+) / ([^/\(\[]+) / Сезон: [^/]+ / [^\(\[]+ \([^\)]+\) \[([0-9]+)(,|-)"),
        re(r"^([^/\(\[]+) / Сезон: [^/]+ / [^\(\[]+ \([^\)]+\) \[([0-9]+)(,|-)"),
        re(r"^([^/\(\[]+) / [^/\(\[]+ / ([^/\(\[]+) / [^\(\[]+ \([^\)]+\) \[([0-9]+)(,|-)"),
        re(r"^([^/\(\[]+) / ([^/\(\[]+) / [^\(\[]+ \([^\)]+\) \[([0-9]+)(,|-)"),
        re(r"^([^/\(\[]+) / [^\(\[]+ \([^\)]+\) \[([0-9]+)(,|-)"),
    ]
});
static OTHER_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\(\[]+) "));
static OTHER_YEAR: LazyLock<Regex> = LazyLock::new(|| re(r" \[([0-9]{4})(,|-) "));

/// Зона дат в задачах (`time.LoadLocation("Asia/Jerusalem")`; без базы зон
/// Go берёт `time.Local`).
fn task_zone(local: &TimeZone) -> TimeZone {
    TimeZone::get("Asia/Jerusalem").unwrap_or_else(|_| local.clone())
}

/// Ошибка страницы. Челлендж и отсрочка браузера отделены от прочих: первый
/// останавливает обход, вторая не тратит бюджет неудач страницы в цикле.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageError {
    /// `errCFChallenge`.
    Challenge,
    /// `core.ErrFlareCooldown`: отказ этого процесса, а не страницы.
    Cooldown(String),
    Other(CronError),
}

impl PageError {
    pub fn into_cron(self) -> CronError {
        match self {
            PageError::Challenge => CronError::new(ERR_CF_CHALLENGE),
            PageError::Cooldown(m) => CronError::new(m),
            PageError::Other(e) => e,
        }
    }

    fn not_authorized(&self) -> bool {
        matches!(self, PageError::Other(e) if e.not_authorized)
    }
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PageError::Challenge => f.write_str(ERR_CF_CHALLENGE),
            PageError::Cooldown(m) => f.write_str(m),
            PageError::Other(e) => write!(f, "{e}"),
        }
    }
}

/// Итог `parse`: как у остальных трекеров, плюс повторы раздач в разных
/// разделах (`duplicates`) и число строк по разделам.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub status: String,
    pub fetched: usize,
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub duplicates: usize,
    pub failed: usize,
    /// `PerCategory`; `None` — `nil` у Go (`work`, `disabled`, отказ входа).
    pub per_category: Option<Box<BTreeMap<String, usize>>>,
}

impl Parsed {
    pub(crate) fn with_status(status: &str) -> Parsed {
        Parsed {
            status: status.into(),
            ..Parsed::default()
        }
    }

    pub(crate) fn add(&mut self, s: SaveCounts) {
        self.added += s.added;
        self.updated += s.updated;
        self.skipped += s.skipped;
        self.duplicates += s.duplicates;
        self.failed += s.failed;
    }

    /// Ответ `/cron/rutracker/parse`.
    pub fn reply(res: Result<Parsed, (Parsed, CronError)>) -> Reply {
        match res {
            Ok(r) => Reply::ok(json!({
                "status": r.status,
                "fetched": r.fetched,
                "added": r.added,
                "updated": r.updated,
                "skipped": r.skipped,
                "duplicates": r.duplicates,
                "failed": r.failed,
                "by_category": r.per_category,
                "text": format!(
                    "fetched={} +{} ~{} ={} dup={} failed={}",
                    r.fetched, r.added, r.updated, r.skipped, r.duplicates, r.failed
                ),
            })),
            Err((r, e)) => Reply {
                status: 500,
                body: json!({"error": e.message, "status": cron_error_status(&e, &r.status)}),
                raw: None,
            },
        }
    }
}

/// Итог записи одной страницы (`saveTorrents`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveCounts {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub duplicates: usize,
    pub failed: usize,
}

/// Чем кончилась отправка формы входа браузером. Четыре исхода требуют
/// разного: при «форма дошла, а сессии нет» Cloudflare не отказывал, и его
/// лестница пауз тут неверна.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserLogin {
    Ok,
    /// Cloudflare отказал и браузеру: лестница Cloudflare.
    Challenged,
    /// Форма дошла до rutracker, сессии нет.
    NoSession,
    /// Капча; паузу в 2 часа уже записал [`Parser::login_via_browser`].
    Captcha,
}

#[derive(Default)]
struct Session {
    /// Кука входа (вместе с куками Cloudflare).
    cookie: String,
    /// Когда она получена; `None` — куки нет.
    obtained: Option<Instant>,
    /// Шаг лестницы [`CF_LOGIN_BACKOFF`]; сбрасывается удачным входом.
    cf_login_failures: usize,
    blocked_until: Option<Instant>,
    block_reason: String,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`: `parsealltask` по расписанию раз
    /// в несколько минут иначе шёл бы одновременно с многочасовым полным
    /// обходом, по одной сессии, одному пути входа и одному лимиту трекера.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    /// Не даёт двум `updatetasksparse` потерять изменения друг друга. Сеть
    /// при этом не держит обычный mutex задач.
    update_lock: tokio::sync::Mutex<()>,
    session: Mutex<Session>,
    zone: TimeZone,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let mut tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        // Задачи разделов, которых нет в таблице (убранные архивы спорта),
        // остаются в файле с прошлых запусков. Их не обходят ни `parsealltask`,
        // ни `parselatest`, а из файла они уходят при первой записи задач.
        // Отличие от Go, как в C# (`f185e09`; там их убирает только
        // `updatetasksparse`).
        let stale: Vec<String> = tasks
            .keys()
            .filter(|cat| category(cat).is_none())
            .cloned()
            .collect();
        for cat in stale {
            let n = tasks.remove(&cat).map_or(0, |l| l.len());
            tracing::info!("rutracker: dropped {n} tasks of cat={cat}: not in the forum table");
        }
        let zone = task_zone(&ctx.local_zone());
        let p = Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            update_lock: tokio::sync::Mutex::new(()),
            session: Mutex::new(Session::default()),
            zone,
        };
        // Сохранённая кука годится, пока ей меньше двух часов.
        let (saved, saved_at) = p.ctx.fetcher.sessions().load_auth(&p.domain());
        if !saved.is_empty() {
            let age = saved_at
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .unwrap_or_default();
            if age < COOKIE_TTL
                && let Some(obtained) = Instant::now().checked_sub(age)
            {
                let mut s = p.lock_session();
                s.cookie = saved;
                s.obtained = Some(obtained);
                drop(s);
                tracing::info!(
                    "rutracker: loaded saved cookie from disk (age={})",
                    go_duration(age)
                );
            }
        }
        p
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.rutracker.clone()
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

    /// `getCookie`: кука входа, если ей меньше двух часов.
    pub fn cookie(&self) -> String {
        let s = self.lock_session();
        match s.obtained {
            Some(t) if !s.cookie.is_empty() && t.elapsed() < COOKIE_TTL => s.cookie.clone(),
            _ => String::new(),
        }
    }

    /// `invalidateCookie`: забыть куку входа в памяти и на диске. Паузу после
    /// отказа не снимает.
    pub fn invalidate_cookie(&self) {
        {
            let mut s = self.lock_session();
            s.cookie.clear();
            s.obtained = None;
        }
        self.ctx.fetcher.sessions().delete_auth(&self.domain());
    }

    /// `noteCFLoginFailure`: следующий шаг лестницы; возвращает выбранное окно.
    pub fn note_cf_login_failure(&self) -> Duration {
        let mut s = self.lock_session();
        let i = s.cf_login_failures.min(CF_LOGIN_BACKOFF.len() - 1);
        let d = CF_LOGIN_BACKOFF[i];
        s.cf_login_failures += 1;
        s.blocked_until = Some(Instant::now() + d);
        s.block_reason = "cloudflare challenge on the login form".into();
        d
    }

    /// `noteLoginFailure`: не входить `d`.
    pub fn note_login_failure(&self, d: Duration, reason: &str) {
        let mut s = self.lock_session();
        s.blocked_until = Instant::now().checked_add(d);
        s.block_reason = reason.into();
    }

    /// `loginBlocked`: сколько ещё ждать и почему; `None` — входить можно.
    pub fn login_blocked(&self) -> Option<(Duration, String)> {
        let s = self.lock_session();
        let remaining = s.blocked_until?.checked_duration_since(Instant::now())?;
        (!remaining.is_zero()).then(|| (remaining, s.block_reason.clone()))
    }

    /// `acceptLoginCookies`: сессия есть, если в ответе есть `bb_session`.
    /// Общий для обоих путей входа — POST и формы в браузере.
    pub fn accept_login_cookies(&self, cookie_str: &str, post_cookie: &str) -> bool {
        if !cookie_str.contains("bb_session") {
            return false;
        }
        // С cf_clearance: страницы идут с этой же строкой, и кука одной
        // сессии не прошла бы Cloudflare.
        let merged = if post_cookie.is_empty() {
            cookie_str.to_string()
        } else {
            merge_cookies(post_cookie, cookie_str)
        };
        {
            let mut s = self.lock_session();
            s.cookie = merged.clone();
            s.obtained = Some(Instant::now());
            s.blocked_until = None;
            s.block_reason.clear();
            s.cf_login_failures = 0;
        }
        self.ctx
            .fetcher
            .sessions()
            .save_auth(&self.domain(), &merged);
        tracing::info!("rutracker: login OK, got bb_session");
        true
    }

    /// `takeLogin`: POST формы обычным клиентом с `cf_clearance` браузера;
    /// Cloudflare отказал — та же форма через браузер. Отказ записывает свою
    /// паузу (кроме «не настроено» и сетевой ошибки).
    async fn take_login(&self) -> bool {
        let ts = self.settings();
        let host = ts.host.trim_end_matches('/').to_string();
        if host.is_empty() || ts.login.u.is_empty() {
            tracing::info!("rutracker: login skipped — no host or login configured");
            return false;
        }
        tracing::info!("rutracker: attempting login to {host} as {}", ts.login.u);
        let login_url = format!("{host}/forum/login.php");
        let fetcher = &self.ctx.fetcher;

        let mut ua = ts.user_agent.trim().to_string();
        let mut post_cookie = ts.cookie.trim().to_string();
        let (flare_cookie, flare_ua) = fetcher.get_flare_cookies(&login_url).await;
        if !flare_cookie.is_empty() {
            post_cookie = merge_cookies(&post_cookie, &flare_cookie);
            if ua.is_empty() {
                ua = flare_ua;
            }
            tracing::info!("rutracker: login using cf_clearance from flaresolverr");
        } else if !post_cookie.contains("cf_clearance") {
            tracing::info!(
                "rutracker: no cf_clearance for the login POST — rutracker's login page issues no \
                 cookies, so the POST goes out bare and falls back to the browser form if \
                 cloudflare refuses it"
            );
        }

        let form = encode_login_form(&ts.login.u, &ts.login.p);
        let mut post_ts = ts.clone();
        post_ts.cookie = post_cookie.clone();
        post_ts.fetch_mode = "standard".into();
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.clone().into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            extra_cookie: String::new(),
            user_agent: ua,
            extra_headers: vec![
                ("Referer".into(), login_url.clone()),
                ("Origin".into(), host.clone()),
            ],
            no_redirect: true,
        };
        let res = match fetcher.request(&login_url, &post_ts, opts).await {
            Ok(r) => r,
            Err(e) => {
                tracing::info!("rutracker: login HTTP error: {e}");
                return false;
            }
        };
        let mitigated = res.header("cf-mitigated").unwrap_or_default();
        tracing::info!(
            "rutracker: login response status={} cf-mitigated={mitigated:?}",
            res.status
        );
        let cookie_str = res
            .set_cookies()
            .iter()
            .map(|line| line.split(';').next().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        if self.accept_login_cookies(&cookie_str, &post_cookie) {
            return true;
        }
        // «Cloudflare не пустил к phpBB» и «rutracker отверг учётные данные»
        // требуют совсем разного.
        let text = decode_body(&res.body);
        if mitigated == "challenge" || looks_like_cf_challenge(&text) {
            tracing::info!(
                "rutracker: login POST was challenged by cloudflare — retrying through the browser"
            );
            let (browser_cookies, outcome) = self
                .login_via_browser(&login_url, &form, &post_cookie)
                .await;
            match outcome {
                BrowserLogin::Ok => {
                    return self.accept_login_cookies(&browser_cookies, &post_cookie);
                }
                BrowserLogin::Captcha => return false,
                BrowserLogin::NoSession => {
                    // Форма дошла до rutracker: Cloudflare не отказывал, и его
                    // короткие первые шаги превратили бы один отказ в сотни
                    // попыток в день.
                    tracing::info!(
                        "rutracker: the login form was refused by rutracker itself, not by \
                         cloudflare — not retrying for {}",
                        go_duration(LOGIN_COOLDOWN)
                    );
                    self.note_login_failure(LOGIN_COOLDOWN, "rutracker refused the login form");
                    return false;
                }
                BrowserLogin::Challenged => {}
            }
            let d = self.note_cf_login_failure();
            tracing::info!(
                "rutracker: login BLOCKED by cloudflare challenge (credentials were never \
                 checked) — not retrying for {}",
                go_duration(d)
            );
            return false;
        }
        if LOGIN_CAPTCHA.is_match(&text) {
            self.log_captcha();
            self.note_login_failure(LOGIN_CAPTCHA_COOLDOWN, "login form is showing a CAPTCHA");
            return false;
        }
        // Только имена: в таком ответе обычно приходит свежая сессия.
        tracing::info!(
            "rutracker: login FAILED — no bb_session; cookies set: [{}]",
            cookie_names(&[&cookie_str])
        );
        self.note_login_failure(LOGIN_COOLDOWN, "credentials rejected");
        false
    }

    fn log_captcha(&self) {
        tracing::info!(
            "rutracker: login form is showing a CAPTCHA — rutracker's anti-bruteforce kicked in \
             after repeated login attempts. No automated login can pass it, and every further \
             attempt refreshes the block. Wait it out, or log in once in a browser and paste that \
             bb_session into init.yaml Rutracker.cookie. Not retrying for {}",
            go_duration(LOGIN_CAPTCHA_COOLDOWN)
        );
    }

    /// `loginViaBrowser`: форму отправляет браузер — клиент, которому
    /// Cloudflare выдал клиренс.
    pub async fn login_via_browser(
        &self,
        login_url: &str,
        post_data: &str,
        cookie: &str,
    ) -> (String, BrowserLogin) {
        let (cookie_str, body) = match self
            .ctx
            .fetcher
            .post_via_browser(login_url, post_data, cookie)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::info!("rutracker: browser login failed: {e}");
                return (String::new(), BrowserLogin::Challenged);
            }
        };
        if LOGIN_CAPTCHA.is_match(&body) {
            self.log_captcha();
            self.note_login_failure(LOGIN_CAPTCHA_COOLDOWN, "login form is showing a CAPTCHA");
            return (String::new(), BrowserLogin::Captcha);
        }
        if cookie_str.contains("bb_session") {
            return (cookie_str, BrowserLogin::Ok);
        }
        if looks_like_cf_challenge(&decode_body(body.as_bytes())) {
            tracing::info!("rutracker: the browser form was challenged by cloudflare as well");
            return (cookie_str, BrowserLogin::Challenged);
        }
        tracing::info!(
            "rutracker: the browser submitted the login form and rutracker set no session — \
             cookies: [{}], body {} bytes, no cloudflare markers in it",
            cookie_names(&[&cookie_str]),
            body.len()
        );
        (cookie_str, BrowserLogin::NoSession)
    }

    /// `ensureLogin`: входит, если куки нет, и называет причину отказа.
    /// Можно звать посреди обхода.
    pub async fn ensure_login(&self) -> Result<(), CronError> {
        if !self.cookie().is_empty() {
            return Ok(());
        }
        let ts = self.settings();
        if ts.host.trim().is_empty() || ts.login.u.trim().is_empty() {
            return Err(CronError::not_authorized(
                "rutracker: login is not configured",
            ));
        }
        if let Some((remaining, reason)) = self.login_blocked() {
            return Err(CronError::not_authorized(format!(
                "rutracker: not retrying login for {} — {reason}",
                go_duration(remaining)
            )));
        }
        if self.take_login().await {
            return Ok(());
        }
        match self.login_blocked() {
            Some((_, reason)) if !reason.is_empty() => Err(CronError::not_authorized(format!(
                "rutracker: login failed — {reason}"
            ))),
            _ => Err(CronError::not_authorized("rutracker: login failed")),
        }
    }

    /// `fetch`: страница общим `Fetcher`, с кукой входа (иначе — `cookie`
    /// конфига). Ответ 5xx и сетевая ошибка повторяются, челлендж — нет.
    async fn fetch(&self, url: &str) -> Result<String, PageError> {
        let ts = self.settings();
        let cookie = match self.cookie() {
            c if c.is_empty() => ts.cookie.clone(),
            c => c,
        };
        let listing = url.contains("viewforum.php");
        for (attempt, delay) in FETCH_DELAYS.iter().enumerate() {
            if !delay.is_zero() {
                // Отсрочка браузера (3 минуты) длиннее всех повторов: каждый
                // следующий получил бы мгновенный отказ.
                if let Some(remaining) = self.ctx.fetcher.flare_cooldown(url) {
                    let remaining = go_duration(remaining);
                    tracing::info!(
                        "rutracker: flaresolverr in cooldown for {remaining} — abandoning retries for {url}"
                    );
                    return Err(PageError::Cooldown(format!(
                        "rutracker: flaresolverr cooldown {remaining}: flaresolverr cooldown"
                    )));
                }
                self.ctx.fixed_pause(*delay).await;
            }
            let last = attempt == FETCH_DELAYS.len() - 1;
            let started = Instant::now();
            let res = self
                .ctx
                .fetcher
                .get_ext(url, &ts, &cookie, &ts.user_agent)
                .await;
            let elapsed = started.elapsed();
            let res = match res {
                Ok(r) => r,
                Err(e) => {
                    tracing::info!(
                        "rutracker: fetch err elapsed={elapsed:?} attempt={} url={url} err={e}",
                        attempt + 1
                    );
                    if last {
                        return Err(PageError::Other(CronError::new(e.to_string())));
                    }
                    continue;
                }
            };
            let text = decode_body(&res.body);
            if looks_like_cf_challenge(&text) || (res.status == 403 && text.trim().is_empty()) {
                tracing::info!(
                    "rutracker: fetch {} elapsed={elapsed:?} attempt={} url={url} — cloudflare challenge",
                    res.status,
                    attempt + 1
                );
                return Err(PageError::Challenge);
            }
            if res.status >= 500 {
                tracing::info!(
                    "rutracker: fetch {} elapsed={elapsed:?} attempt={} bytes={} url={url}",
                    res.status,
                    attempt + 1,
                    res.body.len()
                );
                if last {
                    return Err(PageError::Other(CronError::new(format!(
                        "rutracker returned HTTP {}",
                        res.status
                    ))));
                }
                continue;
            }
            if listing || elapsed > Duration::from_secs(5) {
                tracing::info!(
                    "rutracker: fetch ok elapsed={elapsed:?} status={} bytes={} url={url}",
                    res.status,
                    res.body.len()
                );
            }
            return Ok(text);
        }
        Err(PageError::Other(CronError::new(
            "rutracker fetch exhausted retries",
        )))
    }

    fn page_url(&self, cat: &str, page: i64) -> String {
        let mut url = format!(
            "{}/forum/viewforum.php?f={cat}",
            request_host(&self.settings())
        );
        if page > 0 {
            url.push_str(&format!("&start={}", page.saturating_mul(50)));
        }
        url
    }

    /// `parsePage`. Пустое тело — ошибка, а не «пустая страница»: пустую
    /// `parsealltask` засчитал бы пройденной. Форма входа — сброс куки, вход
    /// и повтор страницы; снова форма — отказ авторизации.
    pub async fn parse_page(&self, cat: &str, page: i64) -> Result<Vec<Torrent>, PageError> {
        let url = self.page_url(cat, page);
        let mut body = self.fetch(&url).await?;
        if body.trim().is_empty() {
            return Err(PageError::Other(CronError::new(format!(
                "rutracker: cat={cat} page={page} returned an empty body"
            ))));
        }
        if looks_like_login_form(&body) {
            tracing::info!(
                "rutracker: cat={cat} page={page} served the login form — re-authenticating"
            );
            self.invalidate_cookie();
            self.ensure_login().await.map_err(PageError::Other)?;
            // Иначе повтор понёс бы в браузер старую куку входа из его сессии.
            self.ctx
                .fetcher
                .invalidate_session(&request_host(&self.settings()));
            body = self.fetch(&url).await?;
            if body.trim().is_empty() || looks_like_login_form(&body) {
                return Err(PageError::Other(CronError::not_authorized(format!(
                    "rutracker: cat={cat} page={page} still served the login form after a fresh login"
                ))));
            }
            tracing::info!("rutracker: re-login recovered cat={cat} page={page}");
        }
        Ok(parse_page_html(
            &self.settings().host,
            cat,
            &body,
            &self.ctx.local_zone(),
        ))
    }

    /// `saveTorrents`: как общий [`crate::save_torrents`], но повтор адреса,
    /// уже записанного в этом прогоне (`seen`), — `duplicates`, и magnet (с
    /// датой) берётся со страницы темы. Запись без magnet — `failed`.
    async fn save(
        &self,
        torrents: Vec<Torrent>,
        seen: &mut HashSet<String>,
    ) -> Result<SaveCounts, CronError> {
        let cfg = self.ctx.config();
        let ts = self.settings();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && ts.log,
        );
        let mut n = SaveCounts::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        for mut incoming in torrents {
            let key = ulov_filedb::name_to_hash(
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
            let url = as_string(incoming.get("url")).trim().to_string();
            if url.is_empty() {
                n.skipped += 1;
                continue;
            }
            if !seen.insert(url.clone()) {
                n.duplicates += 1;
                continue;
            }
            let existing = buckets[&key].get(&url).cloned().flatten();
            let need_magnet = match &existing {
                None => true,
                Some(ex) => {
                    as_string(ex.get("title")) != as_string(incoming.get("title"))
                        || as_string(ex.get("magnet")).trim().is_empty()
                }
            };
            if need_magnet && as_string(incoming.get("magnet")).trim().is_empty() {
                // Ошибка страницы темы не ошибка записи: раздача уйдёт в failed.
                if let Ok(topic) = self.fetch(&url).await
                    && !topic.is_empty()
                {
                    let local = self.ctx.local_zone();
                    if let Some((t, offset)) =
                        parse_topic_create_time(&match1(&TOPIC_TIME, &topic), &local)
                    {
                        incoming.insert(
                            "createTime".into(),
                            gotime::format_rfc3339_nano_at(t, offset).into(),
                        );
                    }
                    let magnet = topic_magnet(&topic);
                    if !magnet.is_empty() {
                        incoming.insert("magnet".into(), magnet.into());
                    }
                }
            }
            let title = as_string(incoming.get("title")).into_owned();
            if need_magnet && as_string(incoming.get("magnet")).trim().is_empty() {
                plog.failed(&url, &title);
                n.failed += 1;
                continue;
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
            bucket.insert(url.clone(), r.torrent);
            changed.insert(key, GoTime::now());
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

    /// `Parse`: страница `page` каждого раздела `parse` (99 из 243). Ошибка
    /// раздела считается в `failed`; если не удалась больше половины
    /// разделов — прогон неудачный.
    pub async fn parse(&self, page: i64) -> Result<Parsed, (Parsed, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(Parsed::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(Parsed::with_status("disabled"));
        }
        if let Err(e) = self.ensure_login().await {
            return Err((Parsed::with_status(crate::STATUS_WORK_LOGIN), e));
        }
        let cats: Vec<&str> = quick_categories().collect();
        let mut res = Parsed::with_status("ok");
        let mut per_category = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut cat_errors = 0;
        tracing::info!(
            "rutracker: starting parse, {} categories, masterDb={} entries",
            cats.len(),
            self.ctx.db.key_count()
        );
        for (i, cat) in cats.iter().enumerate() {
            let items = match self.parse_page(cat, page).await {
                Ok(items) => items,
                Err(PageError::Challenge) => {
                    tracing::info!(
                        "rutracker: aborting after {i}/{} cats — {ERR_CF_CHALLENGE}",
                        cats.len()
                    );
                    res.status = "cf-challenge".into();
                    res.per_category = Some(Box::new(per_category));
                    return Err((res, PageError::Challenge.into_cron()));
                }
                Err(e) => {
                    // Раздел, который не удалось скачать, — данные, которых
                    // прогон не получил, а не тихий день.
                    cat_errors += 1;
                    res.failed += 1;
                    tracing::info!("rutracker: cat {cat} error: {e} (continuing)");
                    continue;
                }
            };
            res.fetched += items.len();
            per_category.insert((*cat).to_string(), items.len());
            if items.is_empty() {
                continue;
            }
            match self.save(items, &mut seen).await {
                Ok(saved) => res.add(saved),
                Err(e) => {
                    tracing::info!("rutracker: cat {cat} save error: {e} (continuing)");
                    continue;
                }
            }
            if (i + 1) % 10 == 0 {
                tracing::info!(
                    "rutracker: progress {}/{} cats, fetched={} added={} dup={}",
                    i + 1,
                    cats.len(),
                    res.fetched,
                    res.added,
                    res.duplicates
                );
            }
        }
        res.per_category = Some(Box::new(per_category));
        if cat_errors > 0 {
            tracing::info!(
                "rutracker: {cat_errors}/{} categories could not be fetched",
                cats.len()
            );
        }
        if cat_errors * 2 > cats.len() {
            res.status = "error".into();
            let e = CronError::new(format!(
                "rutracker: {cat_errors} of {} categories failed to fetch",
                cats.len()
            ));
            return Err((res, e));
        }
        tracing::info!(
            "rutracker: done fetched={} added={} updated={} skipped={} duplicates={} failed={}",
            res.fetched,
            res.added,
            res.updated,
            res.skipped,
            res.duplicates,
            res.failed
        );
        Ok(res)
    }

    /// `UpdateTasksParse`: страницы 0..N-1 по [`effective_page_count`]
    /// каждого из 243 разделов. Челлендж и форма входа останавливают
    /// операцию: пейджер гостевой страницы не читается, и сохранился бы
    /// вырожденный список.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        self.ensure_login().await?;
        let _update = self.update_lock.lock().await;
        for c in &CATEGORIES {
            let cat = c.id;
            let body = match self.fetch(&self.page_url(cat, 0)).await {
                Ok(body) => body,
                Err(PageError::Challenge) => {
                    tracing::info!("rutracker: updatetasksparse aborted — {ERR_CF_CHALLENGE}");
                    return Err(PageError::Challenge.into_cron());
                }
                Err(_) => continue,
            };
            if looks_like_login_form(&body) {
                tracing::info!(
                    "rutracker: cat={cat} root served the login form — the session is dead"
                );
                self.invalidate_cookie();
                return Err(CronError::not_authorized(format!(
                    "rutracker: updatetasksparse: cat={cat} root served the login form"
                )));
            }
            let page_count = effective_page_count(&body);

            let mut tasks = self.lock_tasks();
            let mut pages: BTreeMap<i64, Task> = tasks
                .get(cat)
                .into_iter()
                .flatten()
                .map(|t| (t.page, t.clone()))
                .collect();
            for page in 0..page_count.unwrap_or(1) {
                pages.entry(page).or_insert_with(|| Task {
                    update_time: NEVER.into(),
                    ..Task::new(page)
                });
            }
            let mut merged: Vec<Task> = pages.into_values().collect();
            // Пейджер не разобран — ничего не урезается, как в Go.
            if let Some(n) = page_count {
                let before = merged.len();
                merged.retain(|t| t.page < n);
                let pruned = before - merged.len();
                if pruned > 0 {
                    tracing::info!(
                        "rutracker: updatetasksparse cat={cat} pageCount={n} pruned={pruned} remaining={}",
                        merged.len()
                    );
                }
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

    fn mark_today(&self, cat: &str, page: i64) -> Result<(), CronError> {
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for task in list.iter_mut().filter(|t| t.page == page) {
                task.mark_today_in(&self.zone);
            }
        }
        self.save_tasks(&tasks)
    }

    /// `ParseAllTask`: все страницы текущего цикла. Вход — до проверки флага
    /// занятости, как в Go.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        self.ensure_login().await?;
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        if self.lock_tasks().is_empty() {
            tracing::info!("rutracker: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }

        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let (cycle_state, pending_at_start, total, snapshot) = {
            let mut tasks = self.lock_tasks();
            let zone = &self.zone;
            let (state, pending) = cycle::begin_cycle_with(&path, &mut tasks, true, |task| {
                task_updated_today(task, zone)
            });
            let total = cycle::slots_from_map(&mut tasks).0.len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (state, pending, total, tasks.clone())
        };

        let total_pages: usize = snapshot.values().map(Vec::len).sum();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = SaveCounts::default();
        let mut fetched = 0;
        for (cat, list) in &snapshot {
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle_state)) {
                    continue;
                }
                self.ctx.delay(self.settings().parse_delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(PageError::Challenge) => {
                        tracing::info!(
                            "rutracker: parsealltask aborted at cat={cat} page={} — {ERR_CF_CHALLENGE}",
                            task.page
                        );
                        return Err(PageError::Challenge.into_cron());
                    }
                    Err(e) => {
                        tracing::info!(
                            "rutracker: parsealltask cat={cat} page={} error: {e}",
                            task.page
                        );
                        // Отказ авторизации — не вина страницы, и все
                        // остальные откажут так же: обход останавливается.
                        if e.not_authorized() {
                            tracing::info!(
                                "rutracker: parsealltask stopped at cat={cat} page={} after {processed}/{total_pages} pages: {e}",
                                task.page
                            );
                            return Err(e.into_cron());
                        }
                        // Отказ этого же процесса (отсрочка браузера) бюджет
                        // неудач страницы не тратит.
                        if !matches!(e, PageError::Cooldown(_)) {
                            self.settle(&cycle_state, cat, task.page, false);
                        }
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "rutracker: parsealltask cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    self.settle(&cycle_state, cat, task.page, true);
                    continue;
                }
                let n = items.len();
                let saved = match self.save(items, &mut HashSet::new()).await {
                    Ok(saved) => saved,
                    Err(e) => {
                        tracing::info!(
                            "rutracker: parsealltask cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                fetched += n;
                add_counts(&mut sum, saved);
                tracing::info!(
                    "rutracker: parsealltask cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    saved.added,
                    saved.skipped,
                    saved.failed
                );
                self.settle(&cycle_state, cat, task.page, true);
            }
        }
        let pending_left = cycle::count_pending(&mut self.lock_tasks(), &cycle_state);
        tracing::info!(
            "rutracker: parsealltask done processed={processed}/{total_pages} fetched={fetched} added={} updated={} skipped={} failed={} errors={errs}",
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        tracing::info!(
            "rutracker: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{total}",
            cycle_state.cycle_id
        );
        Ok("ok".into())
    }

    /// `ParseLatest`: первые `pages` страниц каждого раздела. Ответ — строки
    /// `<раздел> - <страница>` для непустых сохранённых страниц.
    pub async fn parse_latest(&self, pages: i64) -> Result<String, CronError> {
        let Some(_latest) = RunFlag::try_take(&self.latest) else {
            return Ok("work".into());
        };
        self.ensure_login().await?;
        let pages = if pages <= 0 { 5 } else { pages };
        let mut snapshot = self.lock_tasks().clone();
        if snapshot.is_empty() {
            self.update_tasks_parse().await?;
            snapshot = self.lock_tasks().clone();
        }

        let mut lines = Vec::new();
        let (mut processed, mut errs, mut fetched) = (0, 0, 0);
        let mut sum = SaveCounts::default();
        for (cat, list) in &mut snapshot {
            list.sort_by_key(|t| t.page);
            for task in list
                .iter()
                .take(usize::try_from(pages).unwrap_or(usize::MAX))
            {
                self.ctx.delay(self.settings().parse_delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(PageError::Challenge) => {
                        tracing::info!(
                            "rutracker: parselatest aborted at cat={cat} page={} — {ERR_CF_CHALLENGE}",
                            task.page
                        );
                        return Err(PageError::Challenge.into_cron());
                    }
                    Err(e) if e.not_authorized() => {
                        tracing::info!(
                            "rutracker: parselatest stopped at cat={cat} page={}: {e}",
                            task.page
                        );
                        return Err(e.into_cron());
                    }
                    Err(e) => {
                        tracing::info!(
                            "rutracker: parselatest cat={cat} page={} error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "rutracker: parselatest cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    let _ = self.mark_today(cat, task.page);
                    continue;
                }
                let n = items.len();
                let saved = match self.save(items, &mut HashSet::new()).await {
                    Ok(saved) => saved,
                    Err(e) => {
                        tracing::info!(
                            "rutracker: parselatest cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                fetched += n;
                add_counts(&mut sum, saved);
                tracing::info!(
                    "rutracker: parselatest cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    saved.added,
                    saved.skipped,
                    saved.failed
                );
                self.mark_today(cat, task.page)?;
                lines.push(format!("{cat} - {}", task.page));
            }
        }
        tracing::info!(
            "rutracker: parselatest done processed={processed} fetched={fetched} added={} updated={} skipped={} failed={} errors={errs}",
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        if lines.is_empty() {
            return Ok("ok".into());
        }
        Ok(lines.join("\n"))
    }
}

fn add_counts(sum: &mut SaveCounts, s: SaveCounts) {
    sum.added += s.added;
    sum.updated += s.updated;
    sum.skipped += s.skipped;
    sum.duplicates += s.duplicates;
    sum.failed += s.failed;
}

/// Тело формы входа (`url.Values.Encode`: ключи по алфавиту). `login` —
/// «Вход» байтами CP1251.
fn encode_login_form(user: &str, password: &str) -> String {
    let login: &[u8] = b"\xc2\xf5\xee\xe4";
    [
        ("login", login),
        ("login_password", password.as_bytes()),
        ("login_username", user.as_bytes()),
    ]
    .iter()
    .map(|(k, v)| {
        format!(
            "{}={}",
            gourl::query_escape(k.as_bytes()),
            gourl::query_escape(v)
        )
    })
    .collect::<Vec<_>>()
    .join("&")
}

/// `requestHost`: `alias`, иначе `host` (без обрезки `/`).
fn request_host(ts: &TrackerSettings) -> String {
    if !ts.alias.trim().is_empty() {
        return ts.alias.trim().to_string();
    }
    ts.host.trim().to_string()
}

/// `looksLikeRutrackerLoginForm`: поле `login_username` есть, строк списка
/// нет.
pub fn looks_like_login_form(body: &str) -> bool {
    body.contains(r#"name="login_username""#) && !body.contains(r#"class="torTopic""#)
}

/// `looksLikeCFChallenge`: промежуточная страница Cloudflare. Путь
/// `/cdn-cgi/challenge-platform/` признаком не считается: скрипт оттуда есть
/// и на пройденной странице; только `orchestrate/chl_page` — у челленджа.
pub fn looks_like_cf_challenge(body: &str) -> bool {
    if body.contains(r#"class="torTopic""#) {
        return false;
    }
    if body.contains("cf_chl_opt") || body.contains("orchestrate/chl_page") {
        return true;
    }
    body.contains("<title>Just a moment")
}

/// `decodeRutrackerBody`: CP1251, если в нём есть метка страницы rutracker;
/// иначе UTF-8, если метка есть в нём (тело из браузера уже в UTF-8).
///
/// Сохранено как в Go: «rutracker» — латиница и в CP1251 выглядит так же,
/// поэтому страница из браузера с этим словом тоже читается как CP1251, и
/// кириллица в ней портится.
pub fn decode_body(data: &[u8]) -> String {
    let text = decode_cp1251(data);
    if text.contains("rutracker") || text.contains("торрент") {
        return text;
    }
    let raw = String::from_utf8_lossy(data);
    if raw.contains("rutracker") || raw.contains("торрент") {
        return raw.into_owned();
    }
    text
}

/// `match1`: первая группа, обрезанная.
/// magnet со страницы темы. Значение атрибута разэкранируется: `&amp;tr=`
/// в HTML — это `&tr=` в ссылке. Go берёт атрибут как есть.
pub(crate) fn topic_magnet(topic: &str) -> String {
    html_unescape(&match1(&TOPIC_MAGNET, topic))
}

fn match1(re: &Regex, s: &str) -> String {
    re.captures(s)
        .and_then(|c| c.get(1))
        .map_or_else(String::new, |m| m.as_str().trim().to_string())
}

/// `strconv.Atoi` для строки из цифр: пусто — 0, переполнение — MaxInt64.
fn atoi(digits: &str) -> i64 {
    if digits.is_empty() {
        return 0;
    }
    digits.parse().unwrap_or(i64::MAX)
}

/// `replaceBadNames`.
pub fn replace_bad_names(s: &str) -> String {
    go_replace(s, &[("Ё", "Е"), ("ё", "е")])
}

/// `parsePage` без сети: строки `class="torTopic"`.
pub fn parse_page_html(host: &str, cat: &str, body: &str, local: &TimeZone) -> Vec<Torrent> {
    let body = replace_bad_names(body);
    let host = host.trim_end_matches('/');
    let mut out = Vec::new();
    for row in body.split(r#"class="torTopic""#).skip(1) {
        let Some(create_time) = parse_list_time(&match1(&ROW_DATE, row), local) else {
            continue;
        };
        if create_time.is_zero() {
            continue;
        }
        let id = match1(&ROW_TOPIC_ID, row);
        let title = strip_tags_and_collapse_spaces(&html_unescape(&match1(&ROW_TITLE, row)));
        let sid = atoi(&match1(&ROW_SID, row));
        let pir = atoi(&match1(&ROW_PIR, row));
        let size_name = html_unescape(&match1(&ROW_SIZE, row))
            .replace("&nbsp;", " ")
            .trim()
            .to_string();
        if id.is_empty() || title.is_empty() || size_name.is_empty() {
            continue;
        }
        let (mut name, original, relased) = parse_title(cat, &title);
        if name.trim().is_empty() {
            name = first_token_title(&title);
        }
        let types = category_types(cat);
        if types.is_empty() || name.trim().is_empty() {
            continue;
        }
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types,
                url: format!("{host}/forum/viewtopic.php?t={id}"),
                title,
                sid,
                pir,
                size_name,
                create_time: gotime::format_rfc3339_nano(create_time),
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

/// Метка строки раздачи в списке (`TopicRowCount` C#).
const TOR_TOPIC: &str = r#"class="torTopic""#;

/// Число страниц раздела для `updatetasksparse` (`EffectivePageCount` C#,
/// `f185e09`). «Страница 1 из N» — это N страниц, 0..N-1 (`start=page*50`).
/// Go строит задачи 0..N, и задача N у каждого раздела с пейджером — пустая
/// страница «Подходящих тем или сообщений не найдено»; здесь её нет
/// (отличие от Go). Пейджер есть, а строк раздач нет — одна страница, сколько
/// бы их ни обещал пейджер: так выглядит опустевший архив. Пейджера нет —
/// `None`: задача только на странице 0, и ничего не урезается.
pub fn effective_page_count(body: &str) -> Option<i64> {
    let n = FORUM_PAGES
        .captures(body)
        .and_then(|c| c.get(1))
        .map(|m| atoi(m.as_str().trim()))?;
    if !body.contains(TOR_TOPIC) {
        return Some(1);
    }
    Some(n.max(1))
}

/// `firstTokenTitle`: название до первой `[`, `/`, `(` или `|`.
fn first_token_title(title: &str) -> String {
    FIRST_NAME_PART
        .splitn(title, 2)
        .next()
        .unwrap_or("")
        .replace("в 3Д", "")
        .trim()
        .to_string()
}

fn group(c: &regex::Captures<'_>, i: usize) -> String {
    c.get(i).map_or("", |m| m.as_str()).trim().to_string()
}

/// `parseTitle`: имя, оригинальное имя и год по правилам раздела.
pub fn parse_title(cat: &str, title: &str) -> (String, String, i64) {
    match category(cat).map(|c| c.kind) {
        Some(Kind::Movie) => parse_movie_title(title),
        Some(Kind::Serial) => parse_serial_title(title),
        Some(Kind::Other) => {
            let name = OTHER_NAME
                .captures(title)
                .map(|c| group(&c, 1))
                .unwrap_or_default();
            let year = OTHER_YEAR
                .captures(title)
                .map_or(0, |c| atoi(&group(&c, 1)));
            if SERIAL_WORDS.is_match(&name) {
                return Default::default();
            }
            (name, String::new(), year)
        }
        None => Default::default(),
    }
}

fn parse_movie_title(title: &str) -> (String, String, i64) {
    for (i, r) in MOVIE_TITLES.iter().enumerate() {
        let Some(c) = r.captures(title) else {
            continue;
        };
        let name = c.get(1).map_or("", |m| m.as_str()).replace("в 3Д", "");
        let name = name.trim().to_string();
        if i == 2 {
            return (
                name,
                String::new(),
                atoi(c.get(2).map_or("", |m| m.as_str())),
            );
        }
        let original = go_replace(
            c.get(2).map_or("", |m| m.as_str()),
            &[(" in 3D", ""), (" 3D", "")],
        );
        return (
            name,
            original.trim().to_string(),
            atoi(c.get(3).map_or("", |m| m.as_str())),
        );
    }
    Default::default()
}

fn parse_serial_title(title: &str) -> (String, String, i64) {
    if !SERIAL_WORDS.is_match(title) {
        return Default::default();
    }
    for (i, r) in SERIAL_TITLES.iter().enumerate() {
        let Some(c) = r.captures(title) else {
            continue;
        };
        if matches!(i, 3 | 6) {
            let name = group(&c, 1);
            if SERIAL_WORDS.is_match(&name) {
                return Default::default();
            }
            return (
                name,
                String::new(),
                atoi(c.get(2).map_or("", |m| m.as_str())),
            );
        }
        let (name, original) = (group(&c, 1), group(&c, 2));
        if SERIAL_WORDS.is_match(&name) || SERIAL_WORDS.is_match(&original) {
            return Default::default();
        }
        return (name, original, atoi(c.get(3).map_or("", |m| m.as_str())));
    }
    Default::default()
}

/// Дата строки списка: `time.ParseInLocation("2006-01-02 15:04", v,
/// time.Local)`. Шаблон уже отобрал цифры; проверяются диапазоны, как в Go.
pub fn parse_list_time(v: &str, local: &TimeZone) -> Option<GoTime> {
    let b = v.as_bytes();
    if b.len() != 16 || b[4] != b'-' || b[7] != b'-' || b[10] != b' ' || b[13] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let s = v.get(r)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, min) = (num(11..13)?, num(14..16)?);
    crate::godate::civil_in(year, month, day, hour, min, local)
}

/// Дата со страницы темы (`parseTopicCreateTime`): `-` заменяются пробелами,
/// затем `time.ParseInLocation("02.01.06 15:04", v, time.Local)`. Возвращает
/// момент и смещение `time.Local` в нём: Go кладёт в запись `time.Time`, и в
/// бакет он пишется со смещением.
pub fn parse_topic_create_time(v: &str, local: &TimeZone) -> Option<(GoTime, i32)> {
    let v = v.replace('-', " ");
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    let (day, rest) = crate::godate::fixed2(v)?;
    let rest = rest.strip_prefix('.')?;
    let (month, rest) = crate::godate::fixed2(rest)?;
    let rest = rest.strip_prefix('.')?;
    let (yy, rest) = crate::godate::two_char_year(rest)?;
    // Пробел шаблона совпадает с любым числом пробелов (`skip` в Go).
    if !rest.starts_with(' ') {
        return None;
    }
    let rest = rest.trim_start_matches(' ');
    let (hour, rest) = hour_digits(rest)?;
    let rest = rest.strip_prefix(':')?;
    let (min, rest) = crate::godate::fixed2(rest)?;
    if !rest.is_empty() {
        return None;
    }
    let year = if yy >= 69 { yy + 1900 } else { yy + 2000 };
    let t = crate::godate::civil_in(year, month, day, hour, min, local)?;
    let ts = jiff::Timestamp::from_nanosecond(t.unix_nanos()).ok()?;
    let offset = local.to_offset(ts).seconds();
    Some((t, offset))
}

/// Час: одна или две цифры (`getnum(value, false)`).
fn hour_digits(s: &str) -> Option<(i64, &str)> {
    let b = s.as_bytes();
    if b.is_empty() || !b[0].is_ascii_digit() {
        return None;
    }
    if b.len() < 2 || !b[1].is_ascii_digit() {
        return Some((i64::from(b[0] - b'0'), &s[1..]));
    }
    crate::godate::fixed2(s)
}

/// `UpdatedToday`: `updateTime` (RFC 3339, иначе без смещения — в зоне
/// задач) — сегодняшняя дата в своей зоне, сравнивается с сегодняшней датой
/// в зоне задач. Пробелы не обрезаются: Go проверяет на пустоту обрезанную
/// строку, а разбирает исходную.
pub fn task_updated_today(task: &Task, loc: &TimeZone) -> bool {
    let v = task.update_time.as_str();
    if v.trim().is_empty() {
        return false;
    }
    let date = if let Some((t, offset)) = gotime::parse_rfc3339_zoned(v) {
        if t.is_zero() {
            return false;
        }
        let (Ok(ts), Ok(off)) = (
            jiff::Timestamp::from_nanosecond(t.unix_nanos()),
            jiff::tz::Offset::from_seconds(offset),
        ) else {
            return false;
        };
        ts.to_zoned_datetime(TimeZone::fixed(off)).date()
    } else if let Some(d) = civil_task_time(v) {
        d
    } else {
        return false;
    };
    date == jiff::Timestamp::now().to_zoned_datetime(loc.clone()).date()
}

/// Раскладки `2006-01-02T15:04:05`, `2006-01-02 15:04:05` (дробь секунд
/// допустима) и `2006-01-02`: дата самой строки — время без смещения
/// читается в зоне задач, и дата в ней та же.
fn civil_task_time(v: &str) -> Option<jiff::civil::Date> {
    let b = v.as_bytes();
    let date_ok = b.len() >= 10
        && b[4] == b'-'
        && b[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .iter()
            .all(|&i| b[i].is_ascii_digit());
    if !date_ok {
        return None;
    }
    let date: jiff::civil::Date = v[..10].parse().ok()?;
    if b.len() == 10 {
        return Some(date);
    }
    let time_ok = b.len() >= 19
        && (b[10] == b'T' || b[10] == b' ')
        && b[13] == b':'
        && b[16] == b':'
        && [11, 12, 14, 15, 17, 18]
            .iter()
            .all(|&i| b[i].is_ascii_digit())
        && (b.len() == 19
            || (b[19] == b'.' && b.len() > 20 && b[20..].iter().all(u8::is_ascii_digit)));
    if !time_ok {
        return None;
    }
    let t: jiff::civil::Time = v[11..19].parse().ok()?;
    let _ = date.to_datetime(t);
    Some(date)
}

/// Разделы в порядке Go-таблицы `rutrackerCategories`. Порядок важен:
/// прогон, упёршийся в отсрочку браузера, теряет хвост, поэтому новые
/// разделы дописываются в конец.
///
/// Отличие от Go, как в C# (`f185e09`): опустевших архивов спорта 2000
/// («Архив (Хоккей)»), 1999 («Архив (Баскетбол)»), 1609 («Архив (Футбол)») и
/// 261 («Архив (Спорт)») в таблице нет. Пейджер у них — сотни страниц по 50
/// тем, но ни одна тема не раздача: `updatetasksparse` строил на них около
/// 2000 задач, и каждая была пустой страницей.
#[rustfmt::skip]
pub static CATEGORIES: [Category; 243] = [
    cat("549", &["movie"], Kind::Movie, true),
    cat("22", &["movie"], Kind::Movie, true),
    cat("1666", &["movie"], Kind::Movie, true),
    cat("941", &["movie"], Kind::Movie, true),
    cat("1950", &["movie"], Kind::Movie, true),
    cat("2090", &["movie"], Kind::Movie, true),
    cat("2221", &["movie"], Kind::Movie, true),
    cat("2091", &["movie"], Kind::Movie, true),
    cat("2092", &["movie"], Kind::Movie, true),
    cat("2093", &["movie"], Kind::Movie, true),
    cat("2200", &["movie"], Kind::Movie, true),
    cat("2540", &["movie"], Kind::Movie, true),
    cat("934", &["movie"], Kind::Movie, true),
    cat("505", &["movie"], Kind::Movie, true),
    cat("252", &["movie"], Kind::Movie, true),
    cat("124", &["movie"], Kind::Movie, true),
    cat("1213", &["multfilm"], Kind::Movie, true),
    cat("2343", &["multfilm"], Kind::Movie, true),
    cat("930", &["multfilm"], Kind::Movie, true),
    cat("2365", &["multfilm"], Kind::Movie, true),
    cat("208", &["multfilm"], Kind::Movie, true),
    cat("539", &["multfilm"], Kind::Movie, true),
    cat("209", &["multfilm"], Kind::Movie, true),
    cat("921", &["multserial"], Kind::Serial, true),
    cat("815", &["multserial"], Kind::Serial, true),
    cat("1460", &["multserial"], Kind::Serial, true),
    cat("1457", &["movie"], Kind::Movie, true),
    cat("2199", &["movie"], Kind::Movie, true),
    cat("313", &["movie"], Kind::Movie, true),
    cat("312", &["movie"], Kind::Movie, true),
    cat("1247", &["movie"], Kind::Movie, true),
    cat("2201", &["movie"], Kind::Movie, true),
    cat("2339", &["movie"], Kind::Movie, true),
    cat("140", &["movie"], Kind::Movie, true),
    cat("842", &["serial"], Kind::Serial, true),
    cat("235", &["serial"], Kind::Serial, true),
    cat("242", &["serial"], Kind::Serial, true),
    cat("819", &["serial"], Kind::Serial, true),
    cat("1531", &["serial"], Kind::Serial, true),
    cat("721", &["serial"], Kind::Serial, true),
    cat("1102", &["serial"], Kind::Serial, true),
    cat("1120", &["serial"], Kind::Serial, true),
    cat("1214", &["serial"], Kind::Serial, true),
    cat("489", &["serial"], Kind::Serial, true),
    cat("387", &["serial"], Kind::Serial, true),
    cat("9", &["serial"], Kind::Serial, true),
    cat("81", &["serial"], Kind::Serial, true),
    cat("915", &["serial"], Kind::Serial, true),
    cat("1939", &["serial"], Kind::Serial, true),
    cat("119", &["serial"], Kind::Serial, true),
    cat("1803", &["serial"], Kind::Serial, true),
    cat("266", &["serial"], Kind::Serial, true),
    cat("193", &["serial"], Kind::Serial, true),
    cat("1690", &["serial"], Kind::Serial, true),
    cat("1459", &["serial"], Kind::Serial, true),
    cat("825", &["serial"], Kind::Serial, true),
    cat("1248", &["serial"], Kind::Serial, true),
    cat("1288", &["serial"], Kind::Serial, true),
    cat("325", &["serial"], Kind::Serial, true),
    cat("534", &["serial"], Kind::Serial, true),
    cat("694", &["serial"], Kind::Serial, true),
    cat("704", &["serial"], Kind::Serial, true),
    cat("1105", &["anime"], Kind::Other, true),
    cat("2491", &["anime"], Kind::Other, true),
    cat("1389", &["anime"], Kind::Other, true),
    cat("709", &["documovie"], Kind::Movie, false),
    cat("2109", &["documovie"], Kind::Movie, false),
    cat("46", &["docuserial", "documovie"], Kind::Other, false),
    cat("671", &["docuserial", "documovie"], Kind::Other, false),
    cat("2177", &["docuserial", "documovie"], Kind::Other, false),
    cat("2538", &["docuserial", "documovie"], Kind::Other, false),
    cat("251", &["docuserial", "documovie"], Kind::Other, false),
    cat("98", &["docuserial", "documovie"], Kind::Other, false),
    cat("97", &["docuserial", "documovie"], Kind::Other, false),
    cat("851", &["docuserial", "documovie"], Kind::Other, false),
    cat("2178", &["docuserial", "documovie"], Kind::Other, false),
    cat("821", &["docuserial", "documovie"], Kind::Other, false),
    cat("2076", &["docuserial", "documovie"], Kind::Other, false),
    cat("56", &["docuserial", "documovie"], Kind::Other, false),
    cat("2123", &["docuserial", "documovie"], Kind::Other, false),
    cat("876", &["docuserial", "documovie"], Kind::Other, false),
    cat("2139", &["docuserial", "documovie"], Kind::Other, false),
    cat("1467", &["docuserial", "documovie"], Kind::Other, false),
    cat("1469", &["docuserial", "documovie"], Kind::Other, false),
    cat("249", &["docuserial", "documovie"], Kind::Other, false),
    cat("552", &["docuserial", "documovie"], Kind::Other, false),
    cat("500", &["docuserial", "documovie"], Kind::Other, false),
    cat("2112", &["docuserial", "documovie"], Kind::Other, false),
    cat("1327", &["docuserial", "documovie"], Kind::Other, false),
    cat("1468", &["docuserial", "documovie"], Kind::Other, false),
    cat("2168", &["docuserial", "documovie"], Kind::Other, false),
    cat("2160", &["docuserial", "documovie"], Kind::Other, false),
    cat("314", &["docuserial", "documovie"], Kind::Other, false),
    cat("1281", &["docuserial", "documovie"], Kind::Other, false),
    cat("2110", &["docuserial", "documovie"], Kind::Other, false),
    cat("979", &["docuserial", "documovie"], Kind::Other, false),
    cat("2169", &["docuserial", "documovie"], Kind::Other, false),
    cat("2164", &["docuserial", "documovie"], Kind::Other, false),
    cat("2166", &["docuserial", "documovie"], Kind::Other, false),
    cat("2163", &["docuserial", "documovie"], Kind::Other, false),
    cat("24", &["tvshow"], Kind::Other, false),
    cat("1959", &["tvshow"], Kind::Other, false),
    cat("939", &["tvshow"], Kind::Other, false),
    cat("1481", &["tvshow"], Kind::Other, false),
    cat("113", &["tvshow"], Kind::Other, false),
    cat("115", &["tvshow"], Kind::Other, false),
    cat("882", &["tvshow"], Kind::Other, false),
    cat("1482", &["tvshow"], Kind::Other, false),
    cat("393", &["tvshow"], Kind::Other, false),
    cat("2537", &["tvshow"], Kind::Other, false),
    cat("532", &["tvshow"], Kind::Other, false),
    cat("827", &["tvshow"], Kind::Other, false),
    cat("1392", &["sport"], Kind::Other, false),
    cat("2475", &["sport"], Kind::Other, false),
    cat("2493", &["sport"], Kind::Other, false),
    cat("2113", &["sport"], Kind::Other, false),
    cat("2482", &["sport"], Kind::Other, false),
    cat("2103", &["sport"], Kind::Other, false),
    cat("2522", &["sport"], Kind::Other, false),
    cat("2485", &["sport"], Kind::Other, false),
    cat("2486", &["sport"], Kind::Other, false),
    cat("2479", &["sport"], Kind::Other, false),
    cat("2089", &["sport"], Kind::Other, false),
    cat("1794", &["sport"], Kind::Other, false),
    cat("845", &["sport"], Kind::Other, false),
    cat("2312", &["sport"], Kind::Other, false),
    cat("343", &["sport"], Kind::Other, false),
    cat("2111", &["sport"], Kind::Other, false),
    cat("1527", &["sport"], Kind::Other, false),
    cat("2069", &["sport"], Kind::Other, false),
    cat("1323", &["sport"], Kind::Other, false),
    cat("2009", &["sport"], Kind::Other, false),
    cat("2010", &["sport"], Kind::Other, false),
    cat("2006", &["sport"], Kind::Other, false),
    cat("2007", &["sport"], Kind::Other, false),
    cat("2005", &["sport"], Kind::Other, false),
    cat("259", &["sport"], Kind::Other, false),
    cat("2004", &["sport"], Kind::Other, false),
    cat("2001", &["sport"], Kind::Other, false),
    cat("2002", &["sport"], Kind::Other, false),
    cat("283", &["sport"], Kind::Other, false),
    cat("1997", &["sport"], Kind::Other, false),
    cat("2003", &["sport"], Kind::Other, false),
    cat("1608", &["sport"], Kind::Other, false),
    cat("2294", &["sport"], Kind::Other, false),
    cat("1229", &["sport"], Kind::Other, false),
    cat("1693", &["sport"], Kind::Other, false),
    cat("2532", &["sport"], Kind::Other, false),
    cat("136", &["sport"], Kind::Other, false),
    cat("592", &["sport"], Kind::Other, false),
    cat("2533", &["sport"], Kind::Other, false),
    cat("1952", &["sport"], Kind::Other, false),
    cat("1621", &["sport"], Kind::Other, false),
    cat("2075", &["sport"], Kind::Other, false),
    cat("1668", &["sport"], Kind::Other, false),
    cat("1613", &["sport"], Kind::Other, false),
    cat("1614", &["sport"], Kind::Other, false),
    cat("1623", &["sport"], Kind::Other, false),
    cat("1615", &["sport"], Kind::Other, false),
    cat("1630", &["sport"], Kind::Other, false),
    cat("2425", &["sport"], Kind::Other, false),
    cat("2514", &["sport"], Kind::Other, false),
    cat("1616", &["sport"], Kind::Other, false),
    cat("2014", &["sport"], Kind::Other, false),
    cat("1442", &["sport"], Kind::Other, false),
    cat("1491", &["sport"], Kind::Other, false),
    cat("1987", &["sport"], Kind::Other, false),
    cat("1617", &["sport"], Kind::Other, false),
    cat("1620", &["sport"], Kind::Other, false),
    cat("1998", &["sport"], Kind::Other, false),
    cat("1343", &["sport"], Kind::Other, false),
    cat("751", &["sport"], Kind::Other, false),
    cat("1697", &["sport"], Kind::Other, false),
    cat("255", &["sport"], Kind::Other, false),
    cat("260", &["sport"], Kind::Other, false),
    cat("256", &["sport"], Kind::Other, false),
    cat("1986", &["sport"], Kind::Other, false),
    cat("660", &["sport"], Kind::Other, false),
    cat("1551", &["sport"], Kind::Other, false),
    cat("626", &["sport"], Kind::Other, false),
    cat("262", &["sport"], Kind::Other, false),
    cat("1326", &["sport"], Kind::Other, false),
    cat("978", &["sport"], Kind::Other, false),
    cat("1287", &["sport"], Kind::Other, false),
    cat("1188", &["sport"], Kind::Other, false),
    cat("1667", &["sport"], Kind::Other, false),
    cat("1675", &["sport"], Kind::Other, false),
    cat("257", &["sport"], Kind::Other, false),
    cat("875", &["sport"], Kind::Other, false),
    cat("263", &["sport"], Kind::Other, false),
    cat("2073", &["sport"], Kind::Other, false),
    cat("550", &["sport"], Kind::Other, false),
    cat("2124", &["sport"], Kind::Other, false),
    cat("1470", &["sport"], Kind::Other, false),
    cat("528", &["sport"], Kind::Other, false),
    cat("486", &["sport"], Kind::Other, false),
    cat("854", &["sport"], Kind::Other, false),
    cat("2079", &["sport"], Kind::Other, false),
    cat("1336", &["sport"], Kind::Other, false),
    cat("2171", &["sport"], Kind::Other, false),
    cat("1339", &["sport"], Kind::Other, false),
    cat("2455", &["sport"], Kind::Other, false),
    cat("1434", &["sport"], Kind::Other, false),
    cat("2350", &["sport"], Kind::Other, false),
    cat("1472", &["sport"], Kind::Other, false),
    cat("2068", &["sport"], Kind::Other, false),
    cat("2016", &["sport"], Kind::Other, false),
    cat("4", &["multfilm"], Kind::Movie, true), // added 2026-09-25
    cat("7", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("33", &["anime"], Kind::Other, true), // added 2026-09-25
    cat("84", &["multfilm"], Kind::Movie, true), // added 2026-09-25
    cat("100", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("101", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("173", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("189", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("271", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("272", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("498", &["multserial"], Kind::Serial, true), // added 2026-09-25
    cat("572", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("625", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("717", &["serial"], Kind::Other, true), // added 2026-09-25
    cat("718", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("775", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("812", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("820", &["serial"], Kind::Other, true), // added 2026-09-25
    cat("911", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("920", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("1106", &["anime"], Kind::Other, true), // added 2026-09-25
    cat("1171", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("1202", &["documovie"], Kind::Movie, false), // added 2026-09-25
    cat("1242", &["serial"], Kind::Other, true), // added 2026-09-25
    cat("1463", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("1543", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("1577", &["multfilm"], Kind::Movie, true), // added 2026-09-25
    cat("1669", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("1940", &["movie"], Kind::Movie, true), // added 2026-09-25
    cat("1949", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("1985", &["documovie"], Kind::Movie, false), // added 2026-09-25
    cat("2100", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("2366", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("2393", &["serial"], Kind::Serial, true), // added 2026-09-25
    cat("2412", &["serial"], Kind::Other, true), // added 2026-09-25
    // «Теория большого взрыва»: у Go раздела нет (отличие от Go), C# — `a5ca2f2`.
    cat("507", &["serial"], Kind::Serial, true), // added 2026-12-24
];

#[cfg(test)]
#[path = "rutracker_tests.rs"]
mod tests;
