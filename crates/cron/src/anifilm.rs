//! anifilm — аниме-каталог на Yii, порт `cron/anifilm` из jacred-go. Маршрут
//! один — `/cron/anifilm/parse?fullparse=…`, задач и циклов нет.
//!
//! - Восемь разделов (`/releases/page/N?category=<раздел>`): без `fullparse`
//!   — по две страницы, с ним — до 70. Страница пропускается при ошибке, а не
//!   обрывает обход.
//! - **Каталог открыт гостям**, закрыто скачивание. Гостевую страницу
//!   отличает шапка ([`logged_out`]): ссылки на выход нет, а на вход есть.
//!   Если логин задан, такая страница (и ответ 403) сбрасывает сессию и
//!   считается ошибкой страницы. Вход — только в начале прогона, поэтому
//!   после сброса все следующие страницы прогона тоже гостевые: восстановления
//!   посреди обхода нет, как в Go.
//! - Вход — форма `/account/login` с токеном CSRF со страницы входа. Любая
//!   кука в ответах — «вход удался», даже если пароль неверен: тогда первая
//!   же страница окажется гостевой. Ошибки входа в ответ не попадают.
//! - У раздачи без magnet (и при смене названия) качается страница раздачи и
//!   `.torrent` — блока с 1080p, иначе первый; название получает « [1080p]».
//!
//! Отличие от Go: вход — через общий [`Fetcher`](ulov_fetch::Fetcher)
//! (отпечаток и UA Chrome, прокси трекера, без редиректов). Go-шный anifilm
//! входит отдельным `http.Client` с TLS-отпечатком Go и UA
//! `Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36` и пишет
//! в лог начало тела ответа на вход; здесь — только код и число кук.
//!
//! Ещё отличие: если страница раздачи в этот раз не качалась, название
//! остаётся из базы вместе с « [1080p]». Go пишет название из списка, метка
//! пропадает со второго прогона, и `quality` раздачи с 1080p падает до 480
//! насовсем (проверено на живом сайте 2026-12-22).

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, domain_from_host, merge_cookies};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Draft, Torrent, as_string, gourl, merge_torrent, name_to_hash, search_name};

use crate::gojson::go_lossy_utf8;
use crate::goregex::re;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, html_unescape};
use crate::torrent::torrent_to_magnet;
use crate::{CronError, Ctx, ParseResult, ParserLog, Reply, RunFlag, Saved};

const TRACKER: &str = "anifilm";

/// Пауза входа: от любой попытки, сброс сессии её снимает.
const LOGIN_COOLDOWN: Duration = Duration::from_secs(120);

/// Сколько тела страницы входа читает Go (`io.LimitReader`).
const LOGIN_PAGE_LIMIT: usize = 512 * 1024;

const TORRENT_BLOCK: &str = r#"<li class="release__torrents-item">"#;

/// Раздел: адрес, типы, страниц при `fullparse` и без него.
struct CatPage {
    cat: &'static str,
    types: &'static [&'static str],
    full_max: i64,
    quick_max: i64,
}

const CAT_PAGES: [CatPage; 8] = [
    CatPage {
        cat: "serials",
        types: &["anime"],
        full_max: 70,
        quick_max: 2,
    },
    CatPage {
        cat: "ova",
        types: &["anime"],
        full_max: 32,
        quick_max: 2,
    },
    CatPage {
        cat: "ona",
        types: &["anime"],
        full_max: 2,
        quick_max: 2,
    },
    CatPage {
        cat: "movies",
        types: &["anime"],
        full_max: 17,
        quick_max: 2,
    },
    CatPage {
        cat: "dorams",
        types: &["serial"],
        full_max: 10,
        quick_max: 2,
    },
    CatPage {
        cat: "special",
        types: &["anime"],
        full_max: 5,
        quick_max: 2,
    },
    CatPage {
        cat: "hentai",
        types: &["anime"],
        full_max: 5,
        quick_max: 2,
    },
    CatPage {
        cat: "short-serials",
        types: &["anime"],
        full_max: 5,
        quick_max: 2,
    },
];

macro_rules! go_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

go_re!(ITEM_SPLIT, r#"(?i)class="releases__item"#);
go_re!(URL, r#"(?i)<a[^>]+href="/(releases/[^"]+)""#);
go_re!(
    NAME_RU,
    r#"(?i)class="releases__title-russian"[^>]*>([^<]+)</a>"#
);
go_re!(
    NAME_ORIG,
    r#"(?i)class="releases__title-original"[^>]*>([^<]+)</span>"#
);
go_re!(EPISODES, r"(?i)([0-9]+(-[0-9]+)?)\s*из\s*[0-9]+\s*эп");
go_re!(YEAR, r#"(?i)href="/releases/[^"]*">([0-9]{4})</a>"#);
go_re!(YEAR_ALT, r"(?i)table-list__value[^>]*>[^<]*(\d{4})");
go_re!(
    TID,
    r#"(?i)href="/(releases/download-torrent/[0-9]+)"[^>]*>скачать</a>"#
);
go_re!(CLEAN_SPACE, "[\n\r\t ]+");
go_re!(
    CSRF_NAME_FIRST,
    r#"(?i)<input[^>]+name="([^"]*CSRF[^"]*)"[^>]+value="([^"]+)""#
);
go_re!(
    CSRF_VALUE_FIRST,
    r#"(?i)<input[^>]+value="([^"]+)"[^>]+name="([^"]*CSRF[^"]*)""#
);

#[derive(Default)]
struct Session {
    /// `dynCookie`: кука входа или сохранённая.
    cookie: String,
    /// `lastLoginAttempt`.
    last_attempt: Option<Instant>,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    busy: AtomicBool,
    session: Mutex<Session>,
    /// Домен сохранённой сессии — от хоста при запуске, как в Go.
    domain: String,
}

/// Ответ `/cron/anifilm/parse`: ошибок в нём не бывает.
pub fn reply(res: ParseResult) -> Reply {
    ParseResult::reply(Ok(res))
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let domain = domain_from_host(&ctx.config().trackers.anifilm.host);
        // Сохранённая кука берётся без проверки возраста.
        let (saved, _) = ctx.fetcher.sessions().load_auth(&domain);
        if !saved.is_empty() {
            tracing::info!("anifilm: loaded saved cookie from disk");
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
        self.ctx.config().trackers.anifilm.clone()
    }

    fn lock_session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `cookie`: кука входа, иначе кука из конфига.
    fn cookie(&self) -> String {
        let s = self.lock_session();
        if !s.cookie.is_empty() {
            return s.cookie.clone();
        }
        drop(s);
        self.settings().cookie.trim().to_string()
    }

    /// `trackerSettings`: настройки трекера с текущей кукой.
    fn tracker_settings(&self) -> TrackerSettings {
        let mut ts = self.settings();
        let c = self.cookie();
        if !c.is_empty() {
            ts.cookie = c;
        }
        ts
    }

    /// `Parse`: все разделы по порядку. Без `fullparse` — по две страницы и
    /// `createTime` — сейчас; с ним — до `fullMax` страниц и `createTime` на
    /// 2·N суток раньше у страницы N.
    pub async fn parse(&self, fullparse: bool) -> ParseResult {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return ParseResult::with_status("work");
        };
        let host = self.settings().host.trim_end_matches('/').to_string();
        if host.is_empty() {
            return ParseResult::with_status("config missing");
        }
        self.ensure_login().await;

        let mut res = ParseResult::with_status("ok");
        for cp in &CAT_PAGES {
            let max_page = if fullparse { cp.full_max } else { cp.quick_max };
            for page in 1..=max_page {
                if page > 1 {
                    self.ctx.delay(self.settings().parse_delay).await;
                }
                let mut create_time = GoTime::now();
                if fullparse {
                    // AddDate(0, 0, -2·page) в UTC — ровно 2·page суток.
                    let n = create_time.unix_nanos();
                    create_time = GoTime::from_unix(
                        (n.div_euclid(1_000_000_000) as i64) - 2 * page * 86_400,
                        n.rem_euclid(1_000_000_000) as i64,
                    );
                }
                let items = match self
                    .fetch_page(&host, cp.cat, cp.types, page, create_time)
                    .await
                {
                    Ok(items) => items,
                    Err(e) => {
                        tracing::info!("{}", e.message);
                        continue;
                    }
                };
                res.fetched += items.len();
                if items.is_empty() {
                    continue;
                }
                let n = items.len();
                match self.save(&host, items).await {
                    Ok(s) => {
                        res.add(s);
                        tracing::info!(
                            "anifilm: cat={} page {page}/{max_page} fetched={n} added={} skipped={} failed={}",
                            cp.cat,
                            s.added,
                            s.skipped,
                            s.failed
                        );
                    }
                    Err(e) => {
                        tracing::info!("anifilm: cat={} page {page}: {}", cp.cat, e.message);
                        res.failed += n;
                    }
                }
            }
        }
        tracing::info!(
            "anifilm: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        res
    }

    /// `fetchPage`: карточки страницы раздела. Страница без «AniFilm» —
    /// пустая.
    async fn fetch_page(
        &self,
        host: &str,
        cat: &str,
        types: &[&str],
        page: i64,
        create_time: GoTime,
    ) -> Result<Vec<Torrent>, CronError> {
        let url = format!("{host}/releases/page/{page}?category={cat}");
        let body = self.http_get(&url).await?;
        if !body.contains("AniFilm") {
            return Ok(Vec::new());
        }
        Ok(parse_listing(
            host,
            types,
            &body,
            create_time,
            GoTime::now(),
        ))
    }

    /// `ensureLogin`: вход, если куки нет совсем и логин задан. Ошибка входа
    /// только пишется в лог.
    async fn ensure_login(&self) {
        if !self.cookie().is_empty() {
            return;
        }
        if self.settings().login.u.trim().is_empty() {
            return;
        }
        if let Err(e) = self.take_login().await {
            tracing::info!("{}", e.message);
        }
    }

    /// `invalidateCookie`: забыть куку в памяти и на диске и снять паузу
    /// входа.
    fn invalidate_cookie(&self) {
        *self.lock_session() = Session::default();
        self.ctx.fetcher.sessions().delete_auth(&self.domain);
    }

    /// `takeLogin`: страница входа (токен CSRF и её куки), затем POST формы.
    /// В паузе входа — ничего, без ошибки.
    pub(crate) async fn take_login(&self) -> Result<(), CronError> {
        {
            let mut s = self.lock_session();
            if s.last_attempt
                .is_some_and(|at| at.elapsed() < LOGIN_COOLDOWN)
            {
                return Ok(());
            }
            s.last_attempt = Some(Instant::now());
        }
        let mut ts = self.settings();
        let host = ts.host.trim_end_matches('/').to_string();
        if host.is_empty() || ts.login.u.trim().is_empty() {
            return Err(CronError::new("anifilm: no host or login configured"));
        }
        tracing::info!("anifilm: attempting login to {host} as {}", ts.login.u);
        let login_url = format!("{host}/account/login");
        ts.cookie.clear();

        let page = self
            .ctx
            .fetcher
            .request(
                &login_url,
                &ts,
                FetchOptions {
                    no_redirect: true,
                    ..FetchOptions::default()
                },
            )
            .await
            .map_err(|e| CronError::new(format!("anifilm: login page error: {e}")))?;
        let mut all_cookies = String::new();
        for part in first_cookie_parts(&page.set_cookies()) {
            all_cookies = merge_cookies(&all_cookies, &part);
        }
        let body = &page.body[..page.body.len().min(LOGIN_PAGE_LIMIT)];
        let Some((csrf_name, csrf_token)) = find_csrf(&go_lossy_utf8(body)) else {
            tracing::info!("anifilm: CSRF token not found in login page");
            return Err(CronError::new("anifilm: CSRF token not found"));
        };
        tracing::info!("anifilm: found CSRF field {csrf_name}");
        tracing::info!("anifilm: login page status={}", page.status);

        let form = login_form(&csrf_name, &csrf_token, &ts.login.u, &ts.login.p);
        ts.cookie = all_cookies.clone();
        let res = self
            .ctx
            .fetcher
            .request(
                &login_url,
                &ts,
                FetchOptions {
                    method: "POST".into(),
                    body: form.into_bytes(),
                    content_type: "application/x-www-form-urlencoded".into(),
                    extra_headers: vec![("Referer".into(), login_url.clone())],
                    no_redirect: true,
                    ..FetchOptions::default()
                },
            )
            .await
            .map_err(|e| CronError::new(format!("anifilm: login error: {e}")))?;
        tracing::info!(
            "anifilm: login response status={} ({} bytes)",
            res.status,
            res.body.len()
        );
        if res.status != 302 && !(200..300).contains(&res.status) {
            return Err(CronError::new(format!(
                "anifilm: login failed status={}",
                res.status
            )));
        }
        let mut final_cookies = all_cookies;
        let mut count = 0;
        for part in first_cookie_parts(&res.set_cookies()) {
            final_cookies = merge_cookies(&final_cookies, &part);
            count += 1;
        }
        if count > 0 || !final_cookies.is_empty() {
            self.lock_session().cookie.clone_from(&final_cookies);
            self.ctx
                .fetcher
                .sessions()
                .save_auth(&self.domain, &final_cookies);
            tracing::info!("anifilm: login OK, new cookies={count}");
            return Ok(());
        }
        tracing::info!("anifilm: login FAILED — no cookies in response");
        Err(CronError::not_authorized("anifilm: login failed"))
    }

    /// `httpGet`: страница как строка. 403 и гостевая страница (если логин
    /// задан) — сброс сессии и ошибка; код ответа больше не проверяется.
    async fn http_get(&self, url: &str) -> Result<String, CronError> {
        let res = self
            .ctx
            .fetcher
            .get(url, &self.tracker_settings())
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        let login_set = !self.settings().login.u.is_empty();
        if res.status == 403 {
            if login_set {
                self.invalidate_cookie();
            }
            return Err(CronError::new("anifilm: 403 Forbidden (cookie expired?)"));
        }
        let body = go_lossy_utf8(&res.body).into_owned();
        if login_set && logged_out(&body) {
            tracing::info!("anifilm: {url} served to a guest (cookie expired, invalidating)");
            self.invalidate_cookie();
            return Err(CronError::new(
                "anifilm: page served to a guest (cookie expired)",
            ));
        }
        Ok(body)
    }

    /// `httpDownload`: байты `.torrent`. 403 — как у [`Parser::http_get`].
    async fn http_download(&self, url: &str) -> Result<Vec<u8>, CronError> {
        let res = self
            .ctx
            .fetcher
            .get(url, &self.tracker_settings())
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if res.status == 403 {
            if !self.settings().login.u.is_empty() {
                self.invalidate_cookie();
            }
            return Err(CronError::new("anifilm: 403 Forbidden (cookie expired?)"));
        }
        Ok(res.body)
    }

    /// `saveTorrents`. Страница раздачи и `.torrent` — у новой раздачи, без
    /// magnet или при смене названия (« [1080p]» не в счёт; иначе название —
    /// из базы, в отличие от Go). Бакет, который
    /// не читается, — ошибка всей страницы, и её бакеты не пишутся.
    async fn save(&self, host: &str, torrents: Vec<Torrent>) -> Result<Saved, CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.anifilm.log,
        );
        let mut n = Saved::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        for mut incoming in torrents {
            let key = name_to_hash(
                &as_string(incoming.get("name")),
                &as_string(incoming.get("originalname")),
            );
            if key == ":" || key.trim().is_empty() {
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
            let url = as_string(incoming.get("url")).into_owned();
            if url.is_empty() {
                n.skipped += 1;
                continue;
            }
            let (exists, existing) = match buckets[&key].get(&url) {
                Some(t) => (true, t.clone()),
                None => (false, None),
            };
            let field = |k: &str| {
                existing
                    .as_ref()
                    .map(|t| as_string(t.get(k)).into_owned())
                    .unwrap_or_default()
            };
            let mut need_magnet = !exists || field("magnet").trim().is_empty();
            if !need_magnet
                && field("title").replace(" [1080p]", "") != as_string(incoming.get("title"))
            {
                need_magnet = true;
            }
            if !need_magnet {
                // Отличие от Go: страница раздачи не качалась, и « [1080p]»
                // взять неоткуда — название остаётся из базы. Go пишет
                // название из списка: метка пропадает, и `quality` у раздачи
                // с 1080p падает до 480 насовсем.
                incoming.insert("title".into(), field("title").into());
            }
            if need_magnet {
                let detail = match self.http_get(&url).await {
                    Ok(d) if !d.is_empty() => d,
                    Ok(_) => {
                        tracing::info!("anifilm: detail page {url} empty response");
                        n.failed += 1;
                        continue;
                    }
                    Err(e) => {
                        tracing::info!("anifilm: detail page {url} error: {}", e.message);
                        n.failed += 1;
                        continue;
                    }
                };
                let mut title = as_string(incoming.get("title")).into_owned();
                let Some(tid) = pick_torrent(&detail, &mut title) else {
                    tracing::info!(
                        "anifilm: tid not found url={url} torrentBlock={} downloadLink={} htmlLen={}",
                        detail.contains("release__torrents"),
                        detail.contains("download-torrent"),
                        detail.len()
                    );
                    n.failed += 1;
                    continue;
                };
                let data = match self.http_download(&format!("{host}/{tid}")).await {
                    Ok(d) if !d.is_empty() => d,
                    Ok(_) | Err(_) => {
                        tracing::info!("anifilm: torrent download failed tid={tid}");
                        n.failed += 1;
                        continue;
                    }
                };
                let magnet = match torrent_to_magnet(&data) {
                    Ok(m) if !m.is_empty() => m,
                    _ => {
                        tracing::info!(
                            "anifilm: magnet extraction failed tid={tid} torrentSize={}",
                            data.len()
                        );
                        n.failed += 1;
                        continue;
                    }
                };
                incoming.insert("title".into(), title.into());
                incoming.insert("magnet".into(), magnet.into());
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
}

/// `loggedOut`: ссылки на выход нет, а на вход есть.
pub fn logged_out(body: &str) -> bool {
    !body.contains("/account/logout") && body.contains("/account/login")
}

/// Первые части строк `Set-Cookie` (`имя=значение`), непустые.
fn first_cookie_parts(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|l| l.split(';').next().unwrap_or("").trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Поле CSRF формы входа: (имя, значение). Сначала `name` до `value`, затем
/// наоборот; значение разэкранируется.
pub fn find_csrf(page: &str) -> Option<(String, String)> {
    let (name, token) = match CSRF_NAME_FIRST.captures(page) {
        Some(m) => (m[1].to_string(), html_unescape(&m[2])),
        None => {
            let m = CSRF_VALUE_FIRST.captures(page)?;
            (m[2].to_string(), html_unescape(&m[1]))
        }
    };
    (!token.is_empty()).then_some((name, token))
}

/// Форма входа как `url.Values.Encode`: ключи по алфавиту, поле-приманка
/// `LoginForm[pass]` пустое.
pub fn login_form(csrf_name: &str, csrf_token: &str, user: &str, password: &str) -> String {
    let mut form: BTreeMap<&str, &str> = BTreeMap::new();
    form.insert(csrf_name, csrf_token);
    form.insert("LoginForm[username]", user);
    form.insert("LoginForm[password]", password);
    form.insert("LoginForm[pass]", "");
    form.iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                gourl::query_escape(k.as_bytes()),
                gourl::query_escape(v.as_bytes())
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Торрент со страницы раздачи: блок с «1080p» и ссылкой на скачивание
/// (тогда к названию — « [1080p]»), иначе первая ссылка «скачать» на
/// странице.
pub fn pick_torrent(detail: &str, title: &mut String) -> Option<String> {
    for block in detail.split(TORRENT_BLOCK) {
        if block.contains("1080p")
            && block.contains(r#"href="/releases/download-torrent/"#)
            && let Some(m) = TID.captures(block)
        {
            if !title.contains(" [1080p]") {
                title.push_str(" [1080p]");
            }
            return Some(m[1].to_string());
        }
    }
    TID.captures(detail).map(|m| m[1].to_string())
}

/// `extract`: первая группа, обрезанная, разэкранированная, с пробелами в
/// одну.
fn extract(re: &Regex, row: &str) -> String {
    let Some(m) = re.captures(row).and_then(|m| m.get(1)) else {
        return String::new();
    };
    let s = html_unescape(m.as_str().trim());
    CLEAN_SPACE.replace_all(&s, " ").trim().to_string()
}

/// Карточки страницы раздела (`fetchPage` после запроса).
pub fn parse_listing(
    host: &str,
    types: &[&str],
    body: &str,
    create_time: GoTime,
    now: GoTime,
) -> Vec<Torrent> {
    let chunks: Vec<&str> = ITEM_SPLIT.split(body).collect();
    if chunks.len() < 2 {
        return Vec::new();
    }
    let now = gotime::format_rfc3339_nano(now);
    let mut out = Vec::new();
    for row in &chunks[1..] {
        if row.trim().is_empty() {
            continue;
        }
        let url_path = extract(&URL, row);
        let mut name = extract(&NAME_RU, row);
        let mut original = extract(&NAME_ORIG, row);
        let episodes = extract(&EPISODES, row);
        if url_path.is_empty() || name.is_empty() {
            continue;
        }
        if original.is_empty() {
            original.clone_from(&name);
        }
        let url = format!("{host}/{}", url_path.trim_start_matches('/'));
        let mut title = name.clone();
        if original != name {
            title = format!("{name} / {original}");
        }
        if !episodes.is_empty() {
            title.push_str(&format!(" ({episodes})"));
        }
        if let Some(idx) = name.find('(')
            && idx > 0
        {
            name = name[..idx].trim().to_string();
        }
        let mut year = extract(&YEAR, row);
        if year.is_empty() {
            year = extract(&YEAR_ALT, row);
        }
        out.push(
            TorrentRecord {
                tracker_name: TRACKER.into(),
                types: types.iter().map(|t| t.to_string()).collect(),
                url,
                title,
                sid: 1,
                pir: 0,
                create_time: gotime::format_rfc3339_nano(create_time),
                update_time: now.clone(),
                search_name: search_name(&name),
                search_orig: search_name(first_non_empty(&[&original, &name])),
                relased: year.parse().unwrap_or(0),
                name,
                original_name: original,
                ..TorrentRecord::default()
            }
            .to_map(),
        );
    }
    out
}

#[cfg(test)]
#[path = "anifilm_tests.rs"]
mod tests;
