//! korsars — трекер на TorrentPier, порт `cron/korsars` из jacred-go.
//!
//! - Каталог закрыт: гость получает 302 на `login.php`, и `Fetcher` приходит
//!   на форму входа (`name="login_username"`, ни одной строки `id="tt-`).
//!   Такая страница — не «тут ничего нет»: кука сбрасывается, вход
//!   повторяется (с паузой после отказа, [`LoginGate`]), страница
//!   запрашивается ещё раз. Не помогло — отказ авторизации, и
//!   `parsealltask`/`parselatest` останавливаются, не тратя бюджет цикла.
//! - Вход — форма `login.php`, сессия — кука `bb_data`; живёт 24 часа по
//!   нашим часам и лежит в `Data/cookie/<домен>.json`.
//! - Строка — кусок страницы от `id="tt-` до следующего; magnet, размер,
//!   сиды и дата берутся из куска. Даты — в Europe/Moscow.
//!
//! Отличия от Go:
//! - Без VIP-статуса magnet в строке нет, и Go такие строки пропускает. Здесь
//!   качается `.torrent` (`dl.php?id=N`): у новой раздачи и при смене названия
//!   или размера. Форма входа вместо файла — вход и ещё одна попытка.
//! - Анонсы с личным ключом (`…/announce.php?uk=<ключ>`) в magnet не попадают,
//!   и из сохранённого magnet они вырезаются, когда раздача встретится снова.
//! - Вход — через общий [`Fetcher`](ulov_fetch::Fetcher) (POST без
//!   редиректов, отпечаток и UA Chrome, прокси трекера). Go-шный korsars
//!   входит отдельным `http.Client` с TLS-отпечатком Go и UA
//!   `Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36`.
//! - Разделы в `parsealltask` и `parselatest` обходятся по имени; в Go это
//!   обход карты. `updatetasksparse` не держит замок задач, пока качает
//!   корни разделов.
//! - Номер страницы в пейджере, не влезающий в int64, пропускается: у Go он
//!   становится MaxInt64, и цикл по страницам не кончается.
//! - Название может содержать теги (`<wbr>` в длинных словах, «AV<wbr>C»):
//!   они снимаются. Шаблон Go (`<b>([^<]+)</b>`) такую строку не узнаёт.
//! - Дата «Сегодня, в 04:02» и «Вчера, в 20:01» (раздачи моложе двух суток)
//!   читается в Europe/Moscow, как и полная: сайт показывает время в UTC+3.
//!   Go такие строки пропускает.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, FetchResult, cookie_names, domain_from_host};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{
    Draft, Torrent, as_string, find_by_tracker_id, gourl, merge_torrent, name_to_hash,
};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::gojson::go_lossy_utf8;
use crate::goregex::re;
use crate::logingate::LoginGate;
use crate::record::TorrentRecord;
use crate::rutracker::{Parsed, SaveCounts};
use crate::text::{html_unescape, strip_tags_and_collapse_spaces};
use crate::torrent::{torrent_to_magnet_public_trackers, without_personal_trackers};
use crate::{CronError, Ctx, ParserLog, RunFlag, STATUS_WORK_LOGIN};

pub const TRACKER: &str = "korsars";

/// Сколько живёт кука входа по нашим часам.
const SESSION_TTL: Duration = Duration::from_secs(24 * 3600);
/// Тем на странице раздела; страницы — `&start=N`.
const ROWS_PER_PAGE: i64 = 50;
/// Пауза перед каждым `.torrent`.
const DOWNLOAD_PAUSE: Duration = Duration::from_millis(500);
/// Столько отказов скачать подряд обрывают обход: дальше отказали бы все.
const MAX_REFUSED: usize = 20;
/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// Разделы фильмов, сериалов и мультфильмов, в порядке исходника Go.
const MOVIE_CATS: [&str; 6] = ["282", "31", "33", "125", "146", "270"];
const SERIAL_CATS: [&str; 12] = [
    "287", "286", "267", "303", "288", "39", "40", "300", "41", "121", "144", "271",
];
const CARTOON_CATS: [&str; 6] = ["43", "44", "277", "46", "272", "273"];

/// `allCats`: все разделы по порядку.
pub fn all_categories() -> impl Iterator<Item = &'static str> {
    MOVIE_CATS
        .iter()
        .chain(SERIAL_CATS.iter())
        .chain(CARTOON_CATS.iter())
        .copied()
}

/// `categoryTypes`. В разделах мультфильмов и фильмы, и сериалы.
pub fn category_types(cat: &str) -> &'static [&'static str] {
    if MOVIE_CATS.contains(&cat) {
        &["movie"]
    } else if SERIAL_CATS.contains(&cat) {
        &["serial"]
    } else if CARTOON_CATS.contains(&cat) {
        &["multfilm", "multserial"]
    } else {
        &[]
    }
}

macro_rules! go_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

go_re!(
    ROW_DATE,
    r"<p>([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2})</p>"
);
go_re!(ROW_TOPIC_ID, r#"<a id="tt-([0-9]+)""#);
go_re!(
    ROW_DATE_RELATIVE,
    r"<p>(Сегодня|Вчера), в ([0-9]{1,2}):([0-9]{2})</p>"
);
// В Go — `<b>([^<]+)</b>`: строка с `<wbr>` в названии терялась. Здесь в
// названии допустимы открывающие теги; закрывающий его обрывает, как раньше.
go_re!(
    ROW_TITLE,
    r#"<a id="tt-[0-9]+"[^>]+>\s*<b>((?:[^<]|<[^/>][^>]*>)+)</b>\s*</a>"#
);
go_re!(ROW_SID, r#"<span class="seedmed"[^>]*><b>([0-9]+)</b>"#);
go_re!(ROW_PIR, r#"<span class="leechmed"[^>]*><b>([0-9]+)</b>"#);
go_re!(
    ROW_SIZE,
    r#"href="\./dl\.php\?id=([0-9]+)"[^>]*>([^<]+)</a>"#
);
go_re!(ROW_MAGNET, r#"href="(magnet:[^"]+)""#);
go_re!(
    PAGER_START,
    r"viewforum\.php\?f=[0-9]+(?:&amp;|&)start=([0-9]+)"
);
go_re!(YEAR, r"\(([0-9]{4})");
go_re!(
    TITLE_SERIAL3,
    r"^([^/\[\(]+) / [^/\[\(]+ / ([^/\[\(]+) \[S[0-9]"
);
go_re!(TITLE_SERIAL2, r"^([^/\[\(]+) / ([^/\[\(]+) \[S[0-9]");
go_re!(TITLE_SERIAL1, r"^([^/\[\(]+) \[S[0-9]");
go_re!(TITLE_MOVIE3, r"^([^/\(]+) / [^/\(]+ / ([^/\(]+) \(");
go_re!(TITLE_MOVIE2, r"^([^/\(]+) / ([^/\(]+) \(");
go_re!(TITLE_MOVIE1, r"^([^/\(]+) \(");
go_re!(FIRST_NAME_PART, r"(\[|/|\(|\|)");

/// Гостевая страница: форма входа и ни одной строки раздела.
pub fn is_login_form(body: &str) -> bool {
    body.contains(r#"name="login_username""#) && !body.contains(r#"id="tt-"#)
}

/// Строка раздела: раздача и номер её `.torrent`.
pub struct Row {
    pub torrent: Torrent,
    pub download: String,
}

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    /// Кука входа и когда её получили.
    session: Mutex<Option<(String, SystemTime)>>,
    gate: LoginGate,
    /// Europe/Moscow: даты списка и отметки задач.
    zone: TimeZone,
}

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        let zone = TimeZone::get("Europe/Moscow").unwrap_or_else(|_| ctx.local_zone());
        let p = Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            session: Mutex::new(None),
            gate: LoginGate::new(TRACKER),
            zone,
        };
        let (saved, saved_at) = p.ctx.fetcher.sessions().load_auth(&p.domain());
        if let Some(at) = saved_at
            && !saved.is_empty()
        {
            let age = SystemTime::now().duration_since(at).unwrap_or_default();
            if age < SESSION_TTL {
                *p.lock_session() = Some((saved, at));
                tracing::info!(
                    "korsars: loaded saved cookie from disk (age={})",
                    ulov_fetch::go_duration(age)
                );
            }
        }
        p
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.korsars.clone()
    }

    fn domain(&self) -> String {
        domain_from_host(&self.settings().host)
    }

    fn lock_session(&self) -> std::sync::MutexGuard<'_, Option<(String, SystemTime)>> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_tasks(&self) -> std::sync::MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `getCookie`: кука входа, если она моложе [`SESSION_TTL`].
    pub fn session_cookie(&self) -> Option<String> {
        let s = self.lock_session();
        let (cookie, at) = s.as_ref()?;
        let age = SystemTime::now().duration_since(*at).unwrap_or_default();
        (!cookie.is_empty() && age < SESSION_TTL).then(|| cookie.clone())
    }

    /// `invalidateCookie`: забыть куку в памяти и на диске.
    fn invalidate_cookie(&self) {
        *self.lock_session() = None;
        let domain = self.domain();
        if !domain.is_empty() {
            self.ctx.fetcher.sessions().delete_auth(&domain);
        }
    }

    /// `takeLogin`: форма `login.php`, сессия — кука `bb_data`. Причины
    /// отказа разные — не настроено, пароль отвергнут, сеть, — и ошибка их
    /// называет.
    async fn take_login(&self) -> Result<(), CronError> {
        let mut ts = self.settings();
        let host = ts.host.trim_end_matches('/').to_string();
        if host.is_empty() || ts.login.u.trim().is_empty() {
            return Err(CronError::not_authorized(
                "korsars: login is not configured",
            ));
        }
        tracing::info!("korsars: attempting login to {host} as {}", ts.login.u);
        // url.Values.Encode: ключи по алфавиту.
        let form = [
            ("autologin", "1"),
            ("login", "Вход"),
            ("login_password", ts.login.p.as_str()),
            ("login_username", ts.login.u.as_str()),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={}", gourl::query_escape(v.as_bytes())))
        .collect::<Vec<_>>()
        .join("&");
        // Go входит отдельным клиентом без куки трекера.
        ts.cookie.clear();
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            extra_headers: vec![("referer".into(), format!("{host}/"))],
            no_redirect: true,
            ..FetchOptions::default()
        };
        let res = self
            .ctx
            .fetcher
            .request(&format!("{host}/login.php"), &ts, opts)
            .await
            .map_err(|e| CronError::new(format!("korsars: login POST failed: {e}")))?;
        tracing::info!("korsars: login response status={}", res.status);
        let cookie = res
            .set_cookies()
            .iter()
            .map(|line| line.split(';').next().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        if !cookie.contains("bb_data") {
            // Только имена: в таком ответе обычно приходит свежая сессия.
            tracing::info!(
                "korsars: login FAILED — no bb_data; cookies set: [{}]",
                cookie_names(&[&cookie])
            );
            return Err(CronError::not_authorized(format!(
                "korsars: login refused (status {}, no bb_data cookie)",
                res.status
            )));
        }
        *self.lock_session() = Some((cookie.clone(), SystemTime::now()));
        self.ctx
            .fetcher
            .sessions()
            .save_auth(&self.domain(), &cookie);
        tracing::info!("korsars: login OK, got bb_data");
        Ok(())
    }

    /// `ensureLogin`: входит, если годной сессии нет; можно звать посреди
    /// обхода.
    pub async fn ensure_login(&self) -> Result<(), CronError> {
        if self.session_cookie().is_some() {
            return Ok(());
        }
        self.gate.hold_off()?;
        self.gate.note(self.take_login().await)
    }

    /// `fetch`: страница с кукой входа (без неё — с кукой из конфига). Код
    /// ответа не проверяется; тело — UTF-8 как есть.
    async fn fetch(&self, url: &str) -> Result<String, CronError> {
        Ok(go_lossy_utf8(&self.get(url).await?.body).into_owned())
    }

    async fn get(&self, url: &str) -> Result<FetchResult, CronError> {
        let mut ts = self.settings();
        if let Some(c) = self.session_cookie() {
            ts.cookie = c;
        }
        self.ctx
            .fetcher
            .get(url, &ts)
            .await
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// Magnet из `.torrent`. `None` — сайт ответил, но не торрентом.
    async fn download_magnet(&self, id: &str) -> Result<Option<String>, CronError> {
        let url = format!("{}/dl.php?id={id}", request_host(&self.settings()));
        for fresh_login in [false, true] {
            self.ctx.fixed_pause(DOWNLOAD_PAUSE).await;
            let res = self.get(&url).await?;
            if let Ok(magnet) = torrent_to_magnet_public_trackers(&res.body) {
                return Ok(Some(magnet));
            }
            if !is_login_form(&go_lossy_utf8(&res.body)) {
                tracing::info!(
                    "korsars: dl.php?id={id} gave no .torrent: http {}, {} bytes",
                    res.status,
                    res.body.len()
                );
                return Ok(None);
            }
            if !fresh_login {
                tracing::info!("korsars: dl.php served the login form — re-authenticating");
                self.invalidate_cookie();
                self.ensure_login().await?;
            }
        }
        Err(CronError::not_authorized(
            "korsars: dl.php still served the login form after a fresh login",
        ))
    }

    fn forum_url(&self, cat: &str) -> String {
        format!("{}/viewforum.php?f={cat}", request_host(&self.settings()))
    }

    async fn fetch_page(&self, cat: &str, page: i64) -> Result<String, CronError> {
        let mut url = self.forum_url(cat);
        if page > 0 {
            url.push_str(&format!("&start={}", page.wrapping_mul(ROWS_PER_PAGE)));
        }
        self.fetch(&url).await
    }

    /// `parsePage`: строки страницы раздела. Форма входа вместо раздела —
    /// сброс куки, вход и ещё одна попытка; снова форма — отказ авторизации.
    pub async fn parse_page(&self, cat: &str, page: i64) -> Result<Vec<Row>, CronError> {
        let mut body = self.fetch_page(cat, page).await?;
        if body.trim().is_empty() {
            // Не тихий ноль: иначе вызывающий засчитал бы страницу пройденной.
            return Err(CronError::new(format!(
                "korsars: cat={cat} page={page} returned an empty body"
            )));
        }
        if is_login_form(&body) {
            tracing::info!(
                "korsars: cat={cat} page={page} served the login form — re-authenticating"
            );
            self.invalidate_cookie();
            self.ensure_login().await?;
            body = self.fetch_page(cat, page).await?;
            if body.trim().is_empty() || is_login_form(&body) {
                return Err(CronError::not_authorized(format!(
                    "korsars: cat={cat} page={page} still served the login form after a fresh login"
                )));
            }
            tracing::info!("korsars: re-login recovered cat={cat} page={page}");
        }
        let today = jiff::Timestamp::now()
            .to_zoned_datetime(self.zone.clone())
            .date();
        Ok(parse_page_html(
            self.settings().host.trim_end_matches('/'),
            cat,
            &body,
            &self.zone,
            today,
        ))
    }

    /// `saveTorrents`. Адрес, уже записанный в этом прогоне (`seen`), —
    /// `duplicates`; раздача, которой нет по адресу, ищется в бакете по номеру
    /// и переезжает. Время бакета — всегда «сейчас»: Go ищет в записи
    /// `time.Time`, а там строка.
    ///
    /// Второе значение — скачивание закрыто: всё разобранное до отказа
    /// записано, обход продолжать незачем.
    async fn save(
        &self,
        rows: Vec<Row>,
        seen: &mut HashSet<String>,
    ) -> Result<(SaveCounts, Option<CronError>), CronError> {
        let cfg = self.ctx.config();
        let plog = ParserLog::new(
            TRACKER,
            &self.ctx.db.data_dir().join("log"),
            cfg.log_parsers && cfg.trackers.korsars.log,
        );
        let mut n = SaveCounts::default();
        let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
        let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
        let mut denied = None;
        let mut refused = 0;
        for row in rows {
            let mut incoming = row.torrent;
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
            let url = as_string(incoming.get("url")).trim().to_string();
            if url.is_empty() {
                n.skipped += 1;
                continue;
            }
            if !seen.insert(url.clone()) {
                n.duplicates += 1;
                continue;
            }
            let bucket = buckets.get_mut(&key).expect("bucket");
            let mut existing = bucket.get(&url).cloned();
            let mut moved = false;
            if existing.is_none()
                && let Some(old) = find_by_tracker_id(bucket, TRACKER, &url)
            {
                existing = bucket.remove(&old);
                moved = true;
            }
            let title = as_string(incoming.get("title")).into_owned();
            let existing = existing.flatten();
            let mut magnet = without_personal_trackers(&as_string(incoming.get("magnet")));
            if magnet.is_empty()
                && let Some(t) = &existing
                && ["title", "sizeName"]
                    .iter()
                    .all(|k| as_string(t.get(*k)) == as_string(incoming.get(*k)))
            {
                magnet = without_personal_trackers(as_string(t.get("magnet")).trim());
            }
            if magnet.is_empty() {
                match self.download_magnet(&row.download).await {
                    Ok(Some(m)) => {
                        refused = 0;
                        magnet = m;
                    }
                    Ok(None) => refused += 1,
                    Err(e) if e.not_authorized => {
                        denied = Some(e);
                        break;
                    }
                    Err(e) => tracing::info!("korsars: {url}: {e}"),
                }
            }
            if magnet.is_empty() {
                plog.failed(&url, &title);
                n.failed += 1;
                if refused == MAX_REFUSED {
                    denied = Some(CronError::not_authorized(format!(
                        "korsars: {MAX_REFUSED} .torrent downloads in a row were refused"
                    )));
                    break;
                }
                continue;
            }
            incoming.insert("magnet".into(), magnet.into());
            let had_record = existing.is_some();
            let r = merge_torrent(existing, &incoming, cfg.tracks_attempt);
            if !r.changed {
                // Как в Go: запись в бакете меняется на месте (кроме
                // переехавшей — её прежний адрес уже удалён).
                if had_record
                    && !moved
                    && let Some(t) = r.torrent
                {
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
        Ok((n, denied))
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `Parse`: страница `page` каждого раздела. Ошибка раздела (и записи)
    /// пропускает раздел; ответ всё равно `ok`.
    pub async fn parse(&self, page: i64) -> Result<Parsed, (Parsed, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(Parsed::with_status("work"));
        };
        if self.ctx.is_disabled(TRACKER) {
            return Ok(Parsed::with_status("disabled"));
        }
        if let Err(e) = self.ensure_login().await {
            return Err((Parsed::with_status(STATUS_WORK_LOGIN), e));
        }
        let mut res = Parsed::with_status("ok");
        let mut per_category = BTreeMap::new();
        let mut seen = HashSet::new();
        tracing::info!(
            "korsars: starting parse, {} categories, page={page}",
            all_categories().count()
        );
        for cat in all_categories() {
            let items = match self.parse_page(cat, page).await {
                Ok(items) => items,
                Err(e) => {
                    tracing::info!("korsars: cat {cat} error: {e} (continuing)");
                    continue;
                }
            };
            res.fetched += items.len();
            per_category.insert(cat.to_string(), items.len());
            if items.is_empty() {
                continue;
            }
            match self.save(items, &mut seen).await {
                Ok((c, denied)) => {
                    res.add(c);
                    if let Some(e) = denied {
                        tracing::info!("korsars: parse stopped at cat={cat}: {e}");
                        return Err((res, e));
                    }
                }
                Err(e) => tracing::info!("korsars: cat {cat} save error: {e} (continuing)"),
            }
        }
        res.per_category = Some(Box::new(per_category));
        tracing::info!(
            "korsars: done fetched={} added={} updated={} skipped={} duplicates={} failed={}",
            res.fetched,
            res.added,
            res.updated,
            res.skipped,
            res.duplicates,
            res.failed
        );
        Ok(res)
    }

    /// `UpdateTasksParse`: страницы разделов до последней в пейджере корня
    /// раздела; страницы за последней убираются. Форма входа на корне не
    /// проверяется: без пейджера у раздела остаётся то, что было.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        self.ensure_login().await?;
        let mut found = Vec::new();
        for cat in all_categories() {
            let Ok(body) = self.fetch(&self.forum_url(cat)).await else {
                continue;
            };
            found.push((cat, max_page(&body)));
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
                    "korsars: updatetasksparse cat={cat} maxPage={max_page} pruned={pruned} remaining={}",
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

    /// `markTaskToday`: страница пройдена сегодня (по Москве).
    fn mark_today(&self, cat: &str, page: i64) {
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for t in list.iter_mut().filter(|t| t.page == page) {
                t.mark_today_in(&self.zone);
            }
        }
        let _ = self.save_tasks(&tasks);
    }

    /// `ParseAllTask`: все страницы задач, не пройденные в текущем цикле
    /// (`force` — все подряд). Вход — раньше проверки флага занятости. Отказ
    /// авторизации останавливает обход.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        self.ensure_login().await?;
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        if self.lock_tasks().is_empty() {
            tracing::info!("korsars: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let zone = self.zone.clone();
        let (cycle, pending_at_start, total, snapshot) = {
            let mut tasks = self.lock_tasks();
            let (c, pending) =
                cycle::begin_cycle_with(&path, &mut tasks, true, |t| updated_today(t, &zone));
            let total = cycle::slots_from_map(&mut tasks).0.len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (c, pending, total, tasks.clone())
        };
        let total_pages: usize = snapshot.values().map(Vec::len).sum();
        let delay = self.settings().parse_delay;
        let (mut processed, mut errs) = (0, 0);
        let mut sum = Parsed::default();
        for (cat, list) in &snapshot {
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle)) {
                    continue;
                }
                self.ctx.delay(delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) if e.not_authorized => {
                        // Страница не виновата: бюджет цикла не тратится, а
                        // остальные упадут так же.
                        tracing::info!(
                            "korsars: parsealltask stopped at cat={cat} page={} after {processed} pages: {e}",
                            task.page
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "korsars: parsealltask cat={cat} page={} error: {e}",
                            task.page
                        );
                        self.settle(&cycle, cat, task.page, false);
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "korsars: parsealltask cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    self.settle(&cycle, cat, task.page, true);
                    continue;
                }
                let n = items.len();
                let s = match self.save(items, &mut HashSet::new()).await {
                    Ok((s, None)) => s,
                    Ok((_, Some(e))) => {
                        tracing::info!(
                            "korsars: parsealltask stopped at cat={cat} page={}: {e}",
                            task.page
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "korsars: parsealltask cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "korsars: parsealltask cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    s.added,
                    s.skipped,
                    s.failed
                );
                self.settle(&cycle, cat, task.page, true);
            }
        }
        tracing::info!(
            "korsars: parsealltask done processed={processed}/{total_pages} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            sum.fetched,
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        let pending_left = cycle::count_pending(&mut self.lock_tasks(), &cycle);
        tracing::info!(
            "korsars: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{total}",
            cycle.cycle_id
        );
        Ok("ok".into())
    }

    /// `ParseLatest`: первые `pages` страниц каждого раздела (по умолчанию 5).
    /// Ответ — `<раздел> - <страница>` через `\n` по странице с раздачами,
    /// без них — `ok`.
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
        let delay = self.settings().parse_delay;
        let mut lines = Vec::new();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = Parsed::default();
        for (cat, list) in &mut snapshot {
            list.sort_by_key(|t| t.page);
            for task in list
                .iter()
                .take(usize::try_from(pages).unwrap_or(usize::MAX))
            {
                self.ctx.delay(delay).await;
                let items = match self.parse_page(cat, task.page).await {
                    Ok(items) => items,
                    Err(e) if e.not_authorized => {
                        tracing::info!(
                            "korsars: parselatest stopped at cat={cat} page={}: {e}",
                            task.page
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "korsars: parselatest cat={cat} page={} error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "korsars: parselatest cat={cat} page={} empty (marking today)",
                        task.page
                    );
                    self.mark_today(cat, task.page);
                    continue;
                }
                let n = items.len();
                let s = match self.save(items, &mut HashSet::new()).await {
                    Ok((s, None)) => s,
                    Ok((_, Some(e))) => {
                        tracing::info!(
                            "korsars: parselatest stopped at cat={cat} page={}: {e}",
                            task.page
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "korsars: parselatest cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "korsars: parselatest cat={cat} page={} fetched={n} added={} skipped={} failed={}",
                    task.page,
                    s.added,
                    s.skipped,
                    s.failed
                );
                self.mark_today(cat, task.page);
                lines.push(format!("{cat} - {}", task.page));
            }
        }
        tracing::info!(
            "korsars: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            sum.fetched,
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

/// `requestHost`: `alias`, иначе `host`, без пробелов по краям.
fn request_host(ts: &TrackerSettings) -> &str {
    let alias = ts.alias.trim();
    if alias.is_empty() {
        ts.host.trim()
    } else {
        alias
    }
}

/// Последняя страница в пейджере: самый большой `start=` (`&amp;` или `&`),
/// делённый на 50; пейджера нет — 0. Число, не влезающее в int64,
/// пропускается: у Go оно — MaxInt64, и цикл по страницам не кончается.
pub fn max_page(body: &str) -> i64 {
    PAGER_START
        .captures_iter(body)
        .filter_map(|c| c[1].parse::<i64>().ok())
        .fold(0, i64::max)
        / ROWS_PER_PAGE
}

/// `match1`: первая группа, обрезанная.
fn match1(re: &Regex, s: &str) -> String {
    re.captures(s)
        .map(|c| c[1].trim().to_string())
        .unwrap_or_default()
}

/// `strconv.Atoi` по строке из цифр: пусто — 0, переполнение — MaxInt64.
fn atoi(digits: &str) -> i64 {
    if digits.is_empty() {
        return 0;
    }
    digits.parse().unwrap_or(i64::MAX)
}

/// `time.ParseInLocation("2006-01-02 15:04", …)`: строка уже в форме шаблона
/// строки, проверяются пределы частей.
pub fn parse_list_date(s: &str, loc: &TimeZone) -> Option<GoTime> {
    let b = s.as_bytes();
    if b.len() != 16 || b[4] != b'-' || b[7] != b'-' || b[10] != b' ' || b[13] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    crate::godate::civil_in(
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        loc,
    )
}

/// «Сегодня, в ЧЧ:ММ» и «Вчера, в ЧЧ:ММ» в `loc`; `today` — сегодняшняя
/// дата там же.
pub fn parse_relative_date(row: &str, today: jiff::civil::Date, loc: &TimeZone) -> Option<GoTime> {
    let c = ROW_DATE_RELATIVE.captures(row)?;
    let day = if &c[1] == "Вчера" {
        today.yesterday().ok()?
    } else {
        today
    };
    crate::godate::civil_in(
        i64::from(day.year()),
        i64::from(day.month()),
        i64::from(day.day()),
        c[2].parse().ok()?,
        c[3].parse().ok()?,
        loc,
    )
}

/// `parsePage` без сети: строки страницы раздела. Строка — кусок от
/// `id="tt-` до следующего. `today` — сегодняшняя дата в `loc`, для
/// «Сегодня» и «Вчера».
pub fn parse_page_html(
    host: &str,
    cat: &str,
    body: &str,
    loc: &TimeZone,
    today: jiff::civil::Date,
) -> Vec<Row> {
    let mut out = Vec::new();
    for chunk in body.split(r#"id="tt-"#).skip(1) {
        let row = format!(r#"<a id="tt-{chunk}"#);
        let id = match1(&ROW_TOPIC_ID, &row);
        let title = strip_tags_and_collapse_spaces(&html_unescape(&match1(&ROW_TITLE, &row)));
        if id.is_empty() || title.is_empty() {
            continue;
        }
        let Some(create_time) = parse_list_date(&match1(&ROW_DATE, &row), loc)
            .or_else(|| parse_relative_date(&row, today, loc))
        else {
            continue;
        };
        let sid = atoi(&match1(&ROW_SID, &row));
        let pir = atoi(&match1(&ROW_PIR, &row));
        let Some(size) = ROW_SIZE.captures(&row) else {
            continue;
        };
        let size_name = html_unescape(&size[2])
            .replace("&nbsp;", " ")
            .trim()
            .to_string();
        let magnet = html_unescape(&match1(&ROW_MAGNET, &row));
        if size_name.is_empty() {
            continue;
        }
        let types = category_types(cat);
        if types.is_empty() {
            continue;
        }
        let (mut name, original, year) = parse_title(&title);
        if name.trim().is_empty() {
            name = first_token_title(&title);
        }
        if name.trim().is_empty() {
            continue;
        }
        out.push(Row {
            download: size[1].into(),
            torrent: TorrentRecord {
                tracker_name: TRACKER.into(),
                types: types.iter().map(|t| (*t).to_string()).collect(),
                url: format!("{host}/viewtopic.php?t={id}"),
                title,
                sid,
                pir,
                size_name,
                create_time: gotime::format_rfc3339_nano(create_time),
                name,
                original_name: original,
                relased: year,
                magnet,
                ..TorrentRecord::default()
            }
            .to_map(),
        });
    }
    out
}

/// `firstTokenTitle`: название до первого `[`, `/`, `(` или `|`.
pub fn first_token_title(title: &str) -> String {
    FIRST_NAME_PART
        .splitn(title, 2)
        .next()
        .unwrap_or(title)
        .trim()
        .to_string()
}

/// `parseTitle`: (имя, оригинал, год) из «RUS [/ ALT] / EN [Sxx] (ГОД) …».
pub fn parse_title(title: &str) -> (String, String, i64) {
    let year = YEAR.captures(title).map_or(0, |c| atoi(&c[1]));
    let two = |re: &Regex| {
        re.captures(title)
            .map(|m| (m[1].trim().to_string(), m[2].trim().to_string(), year))
    };
    let one = |re: &Regex| {
        re.captures(title)
            .map(|m| (m[1].trim().to_string(), String::new(), year))
    };
    two(&TITLE_SERIAL3)
        .or_else(|| two(&TITLE_SERIAL2))
        .or_else(|| one(&TITLE_SERIAL1))
        .or_else(|| two(&TITLE_MOVIE3))
        .or_else(|| two(&TITLE_MOVIE2))
        .or_else(|| one(&TITLE_MOVIE1))
        .unwrap_or((String::new(), String::new(), year))
}

/// `Task.UpdatedToday(loc)` korsars: дата `updateTime` — в смещении самой
/// строки (RFC 3339) или в `loc` (строка без смещения), сравнивается с
/// сегодняшней в `loc`. В отличие от torrentby, строка не обрезается и не
/// переводится в `loc`.
pub fn updated_today(t: &Task, loc: &TimeZone) -> bool {
    let v = t.update_time.as_str();
    if v.trim().is_empty() {
        return false;
    }
    let date = if let Some((time, offset)) = gotime::parse_rfc3339_zoned(v) {
        if time.is_zero() {
            return false;
        }
        let (Ok(ts), Ok(off)) = (
            jiff::Timestamp::from_nanosecond(time.unix_nanos()),
            jiff::tz::Offset::from_seconds(offset),
        ) else {
            return false;
        };
        ts.to_zoned_datetime(TimeZone::fixed(off)).date()
    } else if let Some(d) = civil_task_date(v) {
        d
    } else {
        return false;
    };
    date == jiff::Timestamp::now().to_zoned_datetime(loc.clone()).date()
}

/// Дата из `2006-01-02T15:04:05`, `2006-01-02 15:04:05` или `2006-01-02`
/// (дробь секунд у первых двух допустима, как у `time.Parse`).
fn civil_task_date(v: &str) -> Option<jiff::civil::Date> {
    let b = v.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    if !(digits(0..4)
        && b.get(4) == Some(&b'-')
        && digits(5..7)
        && b.get(7) == Some(&b'-')
        && digits(8..10))
    {
        return None;
    }
    if b.len() > 10 {
        let time_ok = matches!(b[10], b'T' | b' ')
            && digits(11..13)
            && b.get(13) == Some(&b':')
            && digits(14..16)
            && b.get(16) == Some(&b':')
            && digits(17..19)
            && (b.len() == 19 || (b[19] == b'.' && b.len() > 20 && digits(20..b.len())));
        if !time_ok {
            return None;
        }
        let (h, m, s): (i8, i8, i8) = (
            v[11..13].parse().ok()?,
            v[14..16].parse().ok()?,
            v[17..19].parse().ok()?,
        );
        if h > 23 || m > 59 || s > 59 {
            return None;
        }
    }
    jiff::civil::Date::new(
        v[0..4].parse().ok()?,
        v[5..7].parse().ok()?,
        v[8..10].parse().ok()?,
    )
    .ok()
}

#[cfg(test)]
#[path = "korsars_tests.rs"]
mod tests;
