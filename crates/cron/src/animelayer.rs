//! animelayer — аниме-трекер, порт `cron/animelayer` из jacred-go. Маршрут
//! один — `/cron/animelayer/parse?maxpage=N` (по умолчанию 1), задач и
//! циклов нет.
//!
//! - **Каталог открыт гостям, закрыто только скачивание.** Гостевой
//!   `/torrents/anime/` — полный список со всеми строками; отличается только
//!   шапка: ссылки на вход и регистрацию вместо меню профиля
//!   ([`anonymous_marker`]). magnet есть только в `.torrent`
//!   (`/torrent/<id>/download/`), а его гостю не отдают. Поэтому сессия
//!   проверяется до обхода ([`Parser::authorize`]): иначе мёртвая кука дала
//!   бы `parsed=35 failed=35`, и ни одна строка не назвала бы причину.
//! - Гостевая страница посреди обхода — сброс куки, вход и ещё одна попытка;
//!   снова гостевая — отказ авторизации. HTML вместо `.torrent` — тоже отказ:
//!   обход обрывается, но записанное до него сохраняется.
//! - Пауза входа — минута от любой попытки; сброс куки её снимает.
//! - Размер — из строки списка; из `.torrent` — точнее, если он там есть.
//!
//! Отличия от Go:
//! - форма входа уходит через общий [`ulov_fetch::Fetcher`] (отпечаток
//!   Chrome, прокси трекера), а не отдельным `http.Client` с отпечатком Go и
//!   сокращённым User-Agent;
//! - magnet — без адресов трекеров. Единственный анонс `.torrent` —
//!   `bt.animelayer.ru/announce?passkey=…`, личный ключ учётной записи, один
//!   на все раздачи, а magnet раздаётся всем клиентам поиска и `/sync`. Go
//!   берёт `TorrentBytesToMagnet` и публикует ключ.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, cookie_names, domain_from_host};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, gostr, gourl, merge_torrent, name_to_hash, search_name};

use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::save::{ParserLog, Saved};
use crate::text::{first_non_empty, html_unescape};
use crate::torrent::torrent_to_magnet_no_trackers;
use crate::{CronError, Ctx, ParseResult, RunFlag, STATUS_WORK_LOGIN};

const TRACKER: &str = "animelayer";

const LOGIN_COOLDOWN: Duration = Duration::from_secs(60);

const TORRENT_ACCEPT: &str = "application/x-bittorrent,application/octet-stream,*/*";

/// Признак страницы каталога: без него тело — не список, даже с ответом 200.
const CATALOG_MARKER: &str = r#"id="wrapper""#;

/// Признаки гостевой шапки, по порядку проверки.
const ANONYMOUS_MARKERS: [&str; 3] = [r#"id="loginForm""#, "/auth/login/", "/auth/register/"];

/// `core.ErrNotAuthorized`, обёрнутый в `errUnauthorized`.
const ERR_UNAUTHORIZED: &str = "animelayer: session cookie is not authorized: not authorized";

static ROW_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| re(r#"class="torrent-item torrent-item-medium panel""#));
static TITLE_URL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<a href="/(torrent/[a-z0-9]+)/?">([^<]+)</a>"#));
static SID: LazyLock<Regex> = LazyLock::new(|| re(r#"class="icon s-icons-upload"></i>([0-9]+)"#));
static PIR: LazyLock<Regex> = LazyLock::new(|| re(r#"class="icon s-icons-download"></i>([0-9]+)"#));
static SIZE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"s-icons-download"></i>\s*[0-9]+\s*<span[^>]*>[\s\S]*?</span>\s*([0-9]+(?:[.,][0-9]+)?\s*(?:[KMGT]B|[КМГТ]Б))"#,
    )
});
static RESOLUTION_1080: LazyLock<Regex> = LazyLock::new(|| re(r"Разрешение: ?</strong>1920x1080"));
static RESOLUTION_720: LazyLock<Regex> = LazyLock::new(|| re(r"Разрешение: ?</strong>1280x720"));
static YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"Год выхода: ?</strong>([0-9]{4})"));
static NAME_YEAR_SLASH: LazyLock<Regex> =
    LazyLock::new(|| re(r"([^/\[\(]+)\([0-9]{4}\)[^/]+/([^/\[\(]+)"));
static NAME_SLASH: LazyLock<Regex> = LazyLock::new(|| re(r"^([^/\[\(]+)/([^/\[\(]+)"));
static CREATE_FULL: LazyLock<Regex> =
    LazyLock::new(|| re(r">(?:Добавл|Обновл)[^<]+</span>([0-9]+ [^ ]+ [0-9]{4})"));
static CREATE_SHORT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:Добавл|Обновл)[^<]+</span>([^\n<]+) в"));
static LAYER_HASH: LazyLock<Regex> = LazyLock::new(|| re(r"layer_hash=([^;]+)(;|$)"));
static LAYER_ID: LazyLock<Regex> = LazyLock::new(|| re(r"layer_id=([^;]+)(;|$)"));
static PHPSESSID: LazyLock<Regex> = LazyLock::new(|| re(r"PHPSESSID=([^;]+)(;|$)"));
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| re("[\n\r\t\u{00A0} ]+"));
static FALLBACK_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"(\[|\/|\(|\|)"));

/// Месяцы в родительном падеже — номер месяца.
const MONTHS: [(&str, &str); 12] = [
    ("января", "01"),
    ("февраля", "02"),
    ("марта", "03"),
    ("апреля", "04"),
    ("мая", "05"),
    ("июня", "06"),
    ("июля", "07"),
    ("августа", "08"),
    ("сентября", "09"),
    ("октября", "10"),
    ("ноября", "11"),
    ("декабря", "12"),
];

/// Строка списка.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub url: String,
    pub title: String,
    pub name: String,
    pub original: String,
    pub relased: i64,
    pub sid: i64,
    pub pir: i64,
    pub size_name: String,
    pub create_time: GoTime,
}

/// Отказ скачивания: `Auth` обрывает обход, остальное — неудача строки.
#[derive(Debug)]
enum DownloadError {
    Auth(CronError),
    Other(String),
}

#[derive(Default)]
struct Session {
    cookie: String,
    /// `lastLoginAttempt`: от неё считается пауза входа.
    last_attempt: Option<Instant>,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
    session: Mutex<Session>,
    /// Домен сохранённой сессии — от хоста при запуске, как в Go.
    domain: String,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let domain = domain_from_host(&ctx.config().trackers.animelayer.host);
        let (saved, _) = ctx.fetcher.sessions().load_auth(&domain);
        if !saved.is_empty() {
            tracing::info!("animelayer: loaded saved cookie from disk");
        }
        Parser {
            ctx,
            busy: AtomicBool::new(false),
            session: Mutex::new(Session {
                cookie: saved,
                last_attempt: None,
            }),
            domain,
        }
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.animelayer.clone()
    }

    fn lock_session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Адрес каталога: `alias`, иначе `host`, всегда https.
    fn base_host(&self) -> String {
        let ts = self.settings();
        ensure_https(first_non_empty(&[ts.alias.trim(), ts.host.trim()]))
    }

    /// `Parse`: страницы с 1 до `maxpage` (0 и меньше — 1), пока на странице
    /// есть строки.
    pub async fn parse(&self, maxpage: i64) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(ParseResult::with_status("disabled"));
        }
        let maxpage = maxpage.max(1);
        if let Err(e) = self.authorize().await {
            tracing::info!("{}", e.message);
            return Err((ParseResult::with_status(STATUS_WORK_LOGIN), e));
        }
        let mut res = ParseResult::with_status("ok");
        for page in 1..=maxpage {
            let (parsed, saved, err) = self.parse_page(page).await;
            res.fetched += parsed;
            res.add(saved);
            if let Some(e) = err {
                tracing::info!("animelayer: page {page}/{maxpage} error: {}", e.message);
                res.status = "error".into();
                return Err((res, e));
            }
            tracing::info!(
                "animelayer: page {page}/{maxpage} parsed={parsed} added={} skipped={} failed={}",
                saved.added,
                saved.skipped,
                saved.failed
            );
            if parsed == 0 {
                break;
            }
            if page < maxpage {
                self.ctx.delay(self.settings().parse_delay).await;
            }
        }
        tracing::info!(
            "animelayer: done parsed={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `parsePage`: (строк, итог записи, ошибка).
    async fn parse_page(&self, page: i64) -> (usize, Saved, Option<CronError>) {
        let base = self.base_host();
        if base.is_empty() {
            return (0, Saved::default(), None);
        }
        let url = if page > 1 {
            format!("{base}/torrents/anime/?page={page}")
        } else {
            format!("{base}/torrents/anime/")
        };
        let (cookie, body) = match self.fetch_listing(&url, page).await {
            Ok(v) => v,
            Err(e) => return (0, Saved::default(), Some(e)),
        };
        if body.is_empty() {
            return (0, Saved::default(), None);
        }
        let now = GoTime::now();
        let rows = parse_listing(&body, &base, page, now, &self.ctx.local_zone());
        let parsed = rows.len();
        let (saved, err) = self.save(&cookie, rows).await;
        (parsed, saved, err)
    }

    /// `invalidateCookie`: забыть куку в памяти и на диске и снять паузу
    /// входа, чтобы следующий [`Parser::ensure_cookie`] вошёл сразу.
    pub(crate) fn invalidate_cookie(&self) {
        *self.lock_session() = Session::default();
        self.ctx.fetcher.sessions().delete_auth(&self.domain);
    }

    /// `ensureCookie`: кука из конфига, иначе живая, иначе вход — не чаще
    /// раза в минуту от любой попытки.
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
                        "animelayer: login cooldown, retry in {}",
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

    /// `loginConfigured`: кука или пара логин и пароль.
    fn login_configured(&self) -> bool {
        let ts = self.settings();
        !ts.cookie.trim().is_empty()
            || (!ts.login.u.trim().is_empty() && !ts.login.p.trim().is_empty())
    }

    /// `authorize`: сессия есть и каталог её узнаёт; иначе один вход заново.
    pub(crate) async fn authorize(&self) -> Result<(), CronError> {
        if !self.login_configured() {
            return Err(err_no_credentials());
        }
        let cookie = self.ensure_cookie().await?;
        if cookie.trim().is_empty() {
            return Err(CronError::new(
                "animelayer: login produced no session cookie",
            ));
        }
        let ok = self
            .validate_cookie(&cookie)
            .await
            .map_err(|e| wrap("animelayer: cookie check failed", e))?;
        if ok {
            return Ok(());
        }
        if !self.settings().cookie.trim().is_empty() {
            // Куку из init.yaml отсюда не обновить.
            return Err(CronError {
                message: format!("{ERR_UNAUTHORIZED}: replace the cookie in init.yaml"),
                not_authorized: true,
            });
        }
        tracing::info!("animelayer: stored cookie is no longer authorized, re-logging in");
        self.invalidate_cookie();
        let cookie = self.ensure_cookie().await?;
        if cookie.trim().is_empty() {
            return Err(CronError::new(
                "animelayer: re-login produced no session cookie",
            ));
        }
        match self.validate_cookie(&cookie).await {
            Err(e) => Err(wrap("animelayer: cookie check failed after re-login", e)),
            Ok(false) => {
                self.invalidate_cookie();
                Err(CronError {
                    message: format!(
                        "{ERR_UNAUTHORIZED}: a freshly issued cookie was still served the anonymous catalog"
                    ),
                    not_authorized: true,
                })
            }
            Ok(true) => Ok(()),
        }
    }

    /// `validateCookie`: каталог открыт как участнику.
    async fn validate_cookie(&self, cookie: &str) -> Result<bool, CronError> {
        let base = self.base_host();
        if base.is_empty() {
            return Err(CronError::new("animelayer: host is not configured"));
        }
        let url = format!("{base}/torrents/anime/");
        let (body, _) = self.fetch_html(&url, cookie).await?;
        if body.is_empty() {
            return Err(CronError::new(format!(
                "animelayer: empty response from {url}"
            )));
        }
        Ok(body.contains(CATALOG_MARKER) && anonymous_marker(&body).is_none())
    }

    /// `fetchListing`: (кука, страница). Гостевая страница — сброс куки, вход
    /// и ещё одна попытка; снова гостевая — отказ авторизации.
    async fn fetch_listing(&self, url: &str, page: i64) -> Result<(String, String), CronError> {
        let mut last_marker = "";
        for attempt in 0..2 {
            let cookie = self.ensure_cookie().await?;
            let (body, len) = match self.fetch_html(url, &cookie).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::info!(
                        "animelayer: fetchHTML error page={page} url={url} err={}",
                        e.message
                    );
                    return Err(e);
                }
            };
            if body.is_empty() || !body.contains(CATALOG_MARKER) {
                return Err(CronError::new(format!(
                    "animelayer: page {page} returned {len} bytes that are not a catalog page ({url})"
                )));
            }
            let Some(marker) = anonymous_marker(&body) else {
                return Ok((cookie, body));
            };
            last_marker = marker;
            if attempt == 0 && self.settings().cookie.trim().is_empty() {
                tracing::info!(
                    "animelayer: page {page} was served anonymously ({marker}) — cookie expired, re-logging in"
                );
                self.invalidate_cookie();
                continue;
            }
            break;
        }
        Err(CronError::not_authorized(format!(
            "animelayer: page {page} is still served anonymously ({last_marker}) after a fresh login"
        )))
    }

    /// `takeLogin`: POST `/auth/login/` без редиректа; сессия — `layer_hash`
    /// и `layer_id` (и `PHPSESSID`, если есть) из `Set-Cookie`.
    pub(crate) async fn take_login(&self) -> Result<String, CronError> {
        let mut ts = self.settings();
        let host = ensure_https(ts.host.trim());
        if host.is_empty() {
            return Err(CronError::new("animelayer: host is not configured"));
        }
        if ts.login.u.trim().is_empty() || ts.login.p.trim().is_empty() {
            return Err(err_no_credentials());
        }
        // url.Values.Encode: ключи по алфавиту.
        let form = format!(
            "login={}&password={}",
            gourl::query_escape(ts.login.u.as_bytes()),
            gourl::query_escape(ts.login.p.as_bytes())
        );
        ts.cookie.clear();
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            no_redirect: true,
            ..FetchOptions::default()
        };
        let url = format!("{}/auth/login/", host.trim_end_matches('/'));
        let res = self
            .ctx
            .fetcher
            .request(&url, &ts, opts)
            .await
            .map_err(|e| CronError::new(format!("animelayer: login request failed: {e}")))?;
        let (mut hash, mut id, mut sess) = (String::new(), String::new(), String::new());
        for line in res.set_cookies() {
            for part in line.split(", ") {
                if hash.is_empty() {
                    hash = match_first(&LAYER_HASH, part);
                }
                if id.is_empty() {
                    id = match_first(&LAYER_ID, part);
                }
                if sess.is_empty() {
                    sess = match_first(&PHPSESSID, part);
                }
            }
        }
        if hash.is_empty() || id.is_empty() {
            // Неверный пароль, переименованная кука и страница ошибки.
            return Err(CronError::new(format!(
                "animelayer: login POST returned {} without layer_hash/layer_id cookies",
                res.status
            )));
        }
        let mut cookie = format!("layer_hash={hash};layer_id={id}");
        if !sess.is_empty() {
            cookie.push_str(";PHPSESSID=");
            cookie.push_str(&sess);
        }
        tracing::info!(
            "animelayer: login OK, cookies: [{}]",
            cookie_names(&[&cookie])
        );
        Ok(cookie)
    }

    /// `fetchHTML`: (тело, его длина в байтах). Ответ не 2xx — пустое тело.
    async fn fetch_html(&self, url: &str, cookie: &str) -> Result<(String, usize), CronError> {
        let mut ts = self.settings();
        if !cookie.is_empty() {
            ts.cookie = cookie.to_string();
        }
        let res = self
            .ctx
            .fetcher
            .request(url, &ts, FetchOptions::default())
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if !(200..300).contains(&res.status) {
            return Ok((String::new(), 0));
        }
        Ok((res.text(), res.body.len()))
    }

    /// `downloadTorrent`: `.torrent` с `Referer` страницы раздачи. Гостю сайт
    /// отдаёт страницу раздачи (редиректом или вместо файла).
    async fn download(
        &self,
        url: &str,
        referer: &str,
        cookie: &str,
    ) -> Result<Vec<u8>, DownloadError> {
        let mut ts = self.settings();
        if !cookie.is_empty() {
            ts.cookie = cookie.to_string();
        }
        let opts = FetchOptions {
            extra_headers: vec![
                ("Referer".into(), referer.into()),
                ("Accept".into(), TORRENT_ACCEPT.into()),
            ],
            ..FetchOptions::default()
        };
        let res = self
            .ctx
            .fetcher
            .request(url, &ts, opts)
            .await
            .map_err(|e| DownloadError::Other(e.to_string()))?;
        if res.status == 301 || res.status == 302 {
            return Err(DownloadError::Auth(err_unauthorized()));
        }
        if !(200..300).contains(&res.status) {
            return Err(DownloadError::Other(format!(
                "animelayer: download {url} returned status {}",
                res.status
            )));
        }
        if looks_like_html(&res.body) {
            return Err(DownloadError::Auth(err_unauthorized()));
        }
        Ok(res.body)
    }

    /// `saveTorrents`: строки страницы в базу. `.torrent` качается у новой
    /// раздачи, при смене названия и без magnet. Отказ авторизации обрывает
    /// страницу, но записанное до него сохраняется.
    async fn save(&self, cookie: &str, rows: Vec<Row>) -> (Saved, Option<CronError>) {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.animelayer.log,
        );
        let mut n = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        let mut abort = None;
        for row in rows {
            let key = name_to_hash(&row.name, &row.original);
            if key.trim().is_empty() || key == ":" {
                n.skipped += 1;
                continue;
            }
            if !buckets.contains_key(&key) {
                let db = self.ctx.db.clone();
                let k = key.clone();
                let loaded = tokio::task::spawn_blocking(move || db.open_draft(&k)).await;
                match loaded {
                    Ok(Ok(b)) => {
                        buckets.insert(key.clone(), b);
                    }
                    Ok(Err(e)) => return (n, Some(CronError::new(e.to_string()))),
                    Err(e) => return (n, Some(CronError::new(e.to_string()))),
                }
            }
            let (exists, existing) = match buckets[&key].get(&row.url) {
                Some(t) => (true, t.clone()),
                None => (false, None),
            };
            let field = |k: &str| {
                existing
                    .as_ref()
                    .map(|t| as_string(t.get(k)))
                    .unwrap_or_default()
            };
            let mut magnet = String::new();
            let mut size_name = row.size_name.clone();
            if !exists || field("title") != row.title || field("magnet").trim().is_empty() {
                let data = match self
                    .download(&format!("{}download/", row.url), &row.url, cookie)
                    .await
                {
                    Ok(d) => d,
                    Err(DownloadError::Auth(e)) => {
                        // Каталог открыт, а файлы — нет: так же откажут все
                        // оставшиеся строки.
                        tracing::info!(
                            "animelayer: .torrent download returned HTML — cookie is not authorized, aborting run"
                        );
                        self.invalidate_cookie();
                        plog.failed(&row.url, &row.title);
                        n.failed += 1;
                        abort = Some(e);
                        break;
                    }
                    Err(DownloadError::Other(e)) => {
                        tracing::info!("animelayer: download {} failed: {e}", row.url);
                        plog.failed(&row.url, &row.title);
                        n.failed += 1;
                        continue;
                    }
                };
                if data.is_empty() {
                    plog.failed(&row.url, &row.title);
                    n.failed += 1;
                    continue;
                }
                magnet = torrent_to_magnet_no_trackers(&data).unwrap_or_default();
                let from_torrent = torrent_size_name(&data);
                if !from_torrent.trim().is_empty() {
                    size_name = from_torrent;
                }
                if magnet.trim().is_empty() || size_name.trim().is_empty() {
                    plog.failed(&row.url, &row.title);
                    n.failed += 1;
                    continue;
                }
            }
            let incoming = TorrentRecord {
                tracker_name: TRACKER.into(),
                types: vec!["anime".into()],
                url: row.url.clone(),
                title: row.title.clone(),
                sid: row.sid,
                pir: row.pir,
                create_time: gotime::format_rfc3339_nano(row.create_time),
                update_time: gotime::format_rfc3339_nano(GoTime::now()),
                name: row.name.clone(),
                original_name: row.original.clone(),
                relased: row.relased,
                size_name,
                magnet,
                search_name: search_name(&row.name),
                search_orig: search_name(first_non_empty(&[&row.original, &row.name])),
                ..TorrentRecord::default()
            }
            .to_map();

            let had_record = existing.is_some();
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            let bucket = buckets.get_mut(&key).expect("bucket");
            if !r.changed {
                // Как в Go: запись в бакете меняется на месте.
                if had_record && let Some(t) = r.torrent {
                    bucket.insert(row.url, Some(t));
                }
                n.skipped += 1;
                continue;
            }
            changed.insert(key, file_time(r.torrent.as_deref()));
            bucket.insert(row.url.clone(), r.torrent);
            if r.is_new {
                plog.added(&row.url, &row.title);
                n.added += 1;
            } else {
                plog.updated(&row.url, &row.title);
                n.updated += 1;
            }
        }
        let db = self.ctx.db.clone();
        let saved = tokio::task::spawn_blocking(move || {
            for (key, when) in changed {
                if let Some(b) = buckets.remove(&key) {
                    db.save_draft(&key, b, when);
                }
            }
        })
        .await;
        if let Err(e) = saved {
            return (n, Some(CronError::new(e.to_string())));
        }
        (n, abort)
    }
}

fn err_no_credentials() -> CronError {
    CronError::not_authorized("animelayer: no cookie and no login credentials configured")
}

fn err_unauthorized() -> CronError {
    CronError {
        message: ERR_UNAUTHORIZED.into(),
        not_authorized: true,
    }
}

/// `fmt.Errorf("prefix: %w", e)`: признак отказа авторизации сохраняется.
fn wrap(prefix: &str, e: CronError) -> CronError {
    CronError {
        message: format!("{prefix}: {}", e.message),
        not_authorized: e.not_authorized,
    }
}

/// Признак гостевой шапки, если он есть.
pub fn anonymous_marker(body: &str) -> Option<&'static str> {
    ANONYMOUS_MARKERS.into_iter().find(|m| body.contains(m))
}

/// `looksLikeHTML`: первый непробельный байт из первых 64 — `<`.
pub fn looks_like_html(data: &[u8]) -> bool {
    data.iter()
        .take(64)
        .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .is_some_and(|&b| b == b'<')
}

/// `ensureHTTPS`. Хвостовой `/` снимается только у адреса, который уже был
/// https, как в Go.
pub fn ensure_https(host: &str) -> String {
    let host = host.trim();
    if host.is_empty() {
        return String::new();
    }
    let lower = host.to_ascii_lowercase();
    if lower.starts_with("http://") {
        return format!("https://{}", &host[7..]);
    }
    if !lower.starts_with("https://") {
        return format!("https://{host}");
    }
    host.trim_end_matches('/').to_string()
}

/// `parseListing`: строки страницы каталога.
pub fn parse_listing(
    body: &str,
    base_host: &str,
    page: i64,
    now: GoTime,
    zone: &jiff::tz::TimeZone,
) -> Vec<Row> {
    let decoded = html_unescape(&body.replace("&nbsp;", ""));
    let mut rows = Vec::new();
    for raw in ROW_SPLIT.split(&decoded).skip(1) {
        let row = replace_bad_names(raw);
        if row.trim().is_empty() {
            continue;
        }
        let create_time = parse_create_time(&row, page, now, zone);
        if create_time.is_zero() {
            continue;
        }
        let Some(m) = TITLE_URL.captures(&row) else {
            continue;
        };
        let url_path = m[1].trim();
        let mut title = clean_text(&m[2]);
        if url_path.is_empty() || title.is_empty() {
            continue;
        }
        if RESOLUTION_1080.is_match(&row) {
            title.push_str(" [1080p]");
        } else if RESOLUTION_720.is_match(&row) {
            title.push_str(" [720p]");
        }
        let relased = go_atoi(&match_first(&YEAR, &row));
        if relased == 0 {
            continue;
        }
        let (mut name, original) = parse_names(&title);
        if name.trim().is_empty() {
            name = fallback_name(&title);
        }
        if name.trim().is_empty() {
            continue;
        }
        rows.push(Row {
            url: format!(
                "{}/{}/",
                base_host.trim_end_matches('/'),
                url_path.trim_matches('/')
            ),
            sid: go_atoi(&match_first(&SID, &row)),
            pir: go_atoi(&match_first(&PIR, &row)),
            size_name: match_first(&SIZE_NAME, &row).replace(',', "."),
            title,
            name,
            original,
            relased,
            create_time,
        });
    }
    rows
}

/// `parseCreateTime`: «Добавлен/Обновлён» с годом, без года (текущий год),
/// иначе на первой странице — «сейчас», на остальных — нулевое время.
pub fn parse_create_time(row: &str, page: i64, now: GoTime, zone: &jiff::tz::TimeZone) -> GoTime {
    let v = match_first(&CREATE_FULL, row);
    if !v.is_empty()
        && let Some(t) = parse_russian_date(&v, zone)
    {
        return t;
    }
    let v = match_first(&CREATE_SHORT, row);
    if !v.is_empty() {
        let year = jiff::Timestamp::from_nanosecond(now.unix_nanos())
            .map(|t| t.to_zoned_datetime(zone.clone()).year())
            .unwrap_or(1970);
        if let Some(t) = parse_russian_date(&format!("{v} {year}"), zone) {
            return t;
        }
    }
    if page == 1 {
        return now;
    }
    gotime::ZERO
}

/// `parseRussianDate`: «5 марта 2024» или «05.03.2024» — полночь в `zone`.
pub fn parse_russian_date(s: &str, zone: &jiff::tz::TimeZone) -> Option<GoTime> {
    let mut s = gostr::to_lower(s.trim());
    for (name, num) in MONTHS {
        s = s.replace(name, num);
    }
    let s = WHITESPACE.replace_all(&s, " ");
    let (y, m, d) = parse_day_month_year(&s, b' ').or_else(|| parse_day_month_year(&s, b'.'))?;
    let ts = jiff::civil::Date::new(y, m, d)
        .ok()?
        .at(0, 0, 0, 0)
        .to_zoned_datetime(zone.clone())
        .ok()?
        .timestamp();
    Some(GoTime::from_unix(ts.as_second(), 0))
}

/// `time.Parse` с макетом «2 01 2006» (`sep` — пробел) или «2.01.2006»:
/// день — одна или две цифры, месяц — ровно две, год — ровно четыре.
/// Пробел макета — один или несколько пробелов. Диапазоны проверяет
/// вызывающий через `jiff`.
fn parse_day_month_year(s: &str, sep: u8) -> Option<(i16, i8, i8)> {
    let b = s.as_bytes();
    let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    if !digit(0) {
        return None;
    }
    let dl = if digit(1) { 2 } else { 1 };
    let day: i8 = s[..dl].parse().ok()?;
    let mut i = dl;
    let skip_sep = |mut i: usize| -> Option<usize> {
        if sep == b' ' {
            if i < b.len() && b[i] != b' ' {
                return None;
            }
            while i < b.len() && b[i] == b' ' {
                i += 1;
            }
            Some(i)
        } else if b.get(i) == Some(&sep) {
            Some(i + 1)
        } else {
            None
        }
    };
    i = skip_sep(i)?;
    if !(digit(i) && digit(i + 1)) {
        return None;
    }
    let month: i8 = s[i..i + 2].parse().ok()?;
    i = skip_sep(i + 2)?;
    if !(digit(i) && digit(i + 1) && digit(i + 2) && digit(i + 3)) || b.len() != i + 4 {
        return None;
    }
    let year: i16 = s[i..i + 4].parse().ok()?;
    Some((year, month, day))
}

/// `parseNames`: (имя, оригинал) из «Оригинал / Имя» или
/// «Оригинал (ГГГГ) … / Имя».
pub fn parse_names(title: &str) -> (String, String) {
    if let Some(m) = NAME_YEAR_SLASH.captures(title) {
        return (clean_text(&m[2]), clean_text(&m[1]));
    }
    if let Some(m) = NAME_SLASH.captures(title) {
        return (clean_text(&m[2]), clean_text(&m[1]));
    }
    (String::new(), String::new())
}

/// `fallbackName`: название до первой `[`, `/`, `(` или `|`.
pub fn fallback_name(title: &str) -> String {
    clean_text(FALLBACK_SPLIT.splitn(title, 2).next().unwrap_or(""))
}

/// `cleanText`: сущности HTML, пробелы схлопнуты, края обрезаны.
pub fn clean_text(s: &str) -> String {
    let s = html_unescape(s.trim());
    WHITESPACE.replace_all(&s, " ").trim().to_string()
}

/// `replaceBadNames`: NBSP и прочие пробелы — один пробел.
fn replace_bad_names(s: &str) -> String {
    WHITESPACE
        .replace_all(&s.replace('\u{a0}', " "), " ")
        .into_owned()
}

/// `matchFirst`: первая группа, через [`clean_text`].
fn match_first(re: &Regex, s: &str) -> String {
    re.captures(s)
        .and_then(|m| m.get(1))
        .map(|m| clean_text(m.as_str()))
        .unwrap_or_default()
}

/// `strconv.Atoi` без ошибки: не число — 0, переполнение — MaxInt64.
fn go_atoi(s: &str) -> i64 {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    s.parse().unwrap_or(i64::MAX)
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

/// `torrentBytesToSizeName`: сумма длин из `info` — «%.2f» в B, KB, MB, GB,
/// TB по 1024. Нет длины — пустая строка.
pub fn torrent_size_name(data: &[u8]) -> String {
    let size = torrent_total_size(data);
    if size <= 0 {
        return String::new();
    }
    const SUFFIX: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = size as f64;
    let mut i = 0;
    while i < SUFFIX.len() - 1 && val >= 1024.0 {
        val /= 1024.0;
        i += 1;
    }
    format!("{val:.2} {}", SUFFIX[i])
}

/// Разбор bencode, как в `torrentTotalSize`: ошибки там же, где у Go.
struct Bencode<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Bencode<'a> {
    fn more(&self) -> bool {
        self.i < self.b.len() && self.b[self.i] != b'e'
    }

    fn close(&mut self) {
        if self.i < self.b.len() {
            self.i += 1;
        }
    }

    /// Строка: цифры (можно ни одной), `:` и столько байт.
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let start = self.i;
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.b.get(self.i) != Some(&b':') {
            return None;
        }
        // Atoi без ошибки: пусто — 0, переполнение — за концом данных.
        let n: usize = std::str::from_utf8(&self.b[start..self.i])
            .ok()
            .and_then(|s| {
                if s.is_empty() {
                    Some(0)
                } else {
                    s.parse().ok()
                }
            })
            .unwrap_or(usize::MAX);
        self.i += 1;
        let end = self.i.checked_add(n).filter(|&e| e <= self.b.len())?;
        let out = &self.b[self.i..end];
        self.i = end;
        Some(out)
    }

    /// Число: `i`, что угодно до `e`. Не число — 0, переполнение — предел.
    fn int(&mut self) -> Option<i64> {
        if self.b.get(self.i) != Some(&b'i') {
            return None;
        }
        self.i += 1;
        let start = self.i;
        while self.i < self.b.len() && self.b[self.i] != b'e' {
            self.i += 1;
        }
        if self.i >= self.b.len() {
            return None;
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).unwrap_or("");
        self.i += 1;
        Some(go_parse_int(text))
    }

    /// Пропустить одно значение. Без рекурсии: вложенность — в стеке.
    fn skip(&mut self) -> Option<()> {
        // true — словарь, false — список.
        let mut stack: Vec<bool> = Vec::new();
        let mut need_value = true;
        loop {
            if need_value {
                match self.b.get(self.i)? {
                    b'i' => {
                        self.int()?;
                    }
                    b'l' => {
                        self.i += 1;
                        stack.push(false);
                    }
                    b'd' => {
                        self.i += 1;
                        stack.push(true);
                    }
                    _ => {
                        self.bytes()?;
                    }
                }
            }
            let Some(&dict) = stack.last() else {
                return Some(());
            };
            if self.more() {
                if dict {
                    self.bytes()?;
                }
                need_value = true;
            } else {
                self.close();
                stack.pop();
                need_value = false;
            }
        }
    }

    /// `parseInfo`: сумма `length` словаря и словарей из `files`, на любой
    /// глубине `files`. Без рекурсии.
    fn info(&mut self) -> Option<i64> {
        enum Frame {
            Info(i64),
            Files,
        }
        if self.b.get(self.i) != Some(&b'd') {
            return None;
        }
        self.i += 1;
        let mut stack = vec![Frame::Info(0)];
        loop {
            match stack.last_mut()? {
                Frame::Info(total) => {
                    if self.more() {
                        let key = self.bytes()?;
                        if key == b"length" {
                            let n = self.int()?;
                            *total = total.wrapping_add(n);
                        } else if key == b"files" && self.b.get(self.i) == Some(&b'l') {
                            self.i += 1;
                            stack.push(Frame::Files);
                        } else {
                            self.skip()?;
                        }
                        continue;
                    }
                    self.close();
                    let Some(Frame::Info(done)) = stack.pop() else {
                        unreachable!("top frame is Info");
                    };
                    if stack.is_empty() {
                        return Some(done);
                    }
                    // Над списком files — словарь, в который он входит.
                    let parent = stack.len() - 2;
                    if let Frame::Info(t) = &mut stack[parent] {
                        *t = t.wrapping_add(done);
                    }
                }
                Frame::Files => {
                    if self.more() {
                        if self.b[self.i] != b'd' {
                            return None;
                        }
                        self.i += 1;
                        stack.push(Frame::Info(0));
                    } else {
                        self.close();
                        stack.pop();
                    }
                }
            }
        }
    }
}

/// `strconv.ParseInt(s, 10, 64)` без ошибки: не число — 0, переполнение —
/// предел со знаком.
fn go_parse_int(s: &str) -> i64 {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    match s.parse::<i64>() {
        Ok(n) => n,
        Err(_) if neg => i64::MIN,
        Err(_) => i64::MAX,
    }
}

/// `torrentTotalSize`: сумма длин `info`; ошибка разбора — 0.
pub fn torrent_total_size(data: &[u8]) -> i64 {
    let mut p = Bencode { b: data, i: 0 };
    if p.b.first() != Some(&b'd') {
        return 0;
    }
    p.i = 1;
    while p.more() {
        let Some(key) = p.bytes() else {
            return 0;
        };
        if key == b"info" {
            return p.info().unwrap_or(0);
        }
        if p.skip().is_none() {
            return 0;
        }
    }
    0
}

#[cfg(test)]
#[path = "animelayer_tests.rs"]
mod tests;
