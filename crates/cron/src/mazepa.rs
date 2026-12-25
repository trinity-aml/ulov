//! mazepa.to — украинский трекер на TorrentPier, порт `cron/mazepa` из jacred-go.
//!
//! - Без входа не обойтись: `.torrent` отдаются только участникам, а magnet в
//!   списке больше нет, у каждой строки только вложение `dl.php?id=<id>`
//!   (id вложения, не темы). Magnet считается из скачанного файла.
//! - Адреса трекеров из файла выбрасываются: mazepa вписывает в них личный
//!   passkey (`uk=…`), а magnet база раздаёт через поиск, Torznab и `/sync`.
//! - Список отдаётся и гостям, целиком, только без вложений. Поэтому протухшая
//!   сессия видна лишь по меню аккаунта ([`logged_out`]), а не по форме входа.
//! - Сессия, умершая посреди обхода, восстанавливается на странице: кука
//!   сбрасывается, вход повторяется (с паузой после отказа, [`LoginGate`]),
//!   страница запрашивается ещё раз. Если и тогда она гостевая — отказ
//!   авторизации, и `parsealltask`/`parselatest` останавливаются, не тратя
//!   бюджет цикла: страница не виновата, а без сессии упадут и все следующие.
//!   В Go до этой правки 445 страниц прода засчитались пройденными, ни разу
//!   не прочитанные.
//!
//! Отличия от Go:
//! - Вход — через общий [`Fetcher`](ulov_fetch::Fetcher) (POST без
//!   редиректов, отпечаток Chrome, прокси трекера), как у toloka, kinozal и
//!   rutracker в Go. Go-шный mazepa входит отдельным `http.Client` с
//!   TLS-отпечатком Go, UA `Mozilla/5.0` и мимо прокси.
//! - Разделы обходятся в постоянном порядке; в Go это обход карты.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use jiff::tz::TimeZone;
use regex::Regex;
use ulov_config::TrackerSettings;
use ulov_fetch::{FetchOptions, cookie_names, domain_from_host};
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::{Torrent, gostr, gourl, search_name};

use crate::cycle::{self, Cycle, Task, Tasks};
use crate::goregex::re;
use crate::logingate::LoginGate;
use crate::record::TorrentRecord;
use crate::text::{first_non_empty, html_unescape};
use crate::torrent::torrent_to_magnet_no_trackers;
use crate::{CronError, Ctx, ParseResult, RunFlag, STATUS_WORK_LOGIN};

pub const TRACKER: &str = "mazepa";

/// Сколько живёт кука входа по нашим часам. Это догадка о сроке сессии на
/// сервере; авторитет — сервер, поэтому гостевая страница и восстанавливается.
const SESSION_TTL: Duration = Duration::from_secs(2 * 3600);
/// Тем на странице списка; страницы — `?start=N`.
const ROWS_PER_PAGE: i64 = 50;
/// Пауза `Parse` между страницами списка (в Go зашита).
const PAGE_PAUSE: Duration = Duration::from_millis(800);
/// Пауза после каждого скачанного `.torrent` (в Go зашита).
const ATTACHMENT_PAUSE: Duration = Duration::from_millis(300);
/// `updateTime` новой страницы задач.
const NEVER: &str = "0001-01-01T00:00:00";

/// Разделы форума и тип записи, в порядке исходника Go.
pub const CATEGORIES: [(&str, &str); 27] = [
    // Українські фільми
    ("37", "movie"),
    ("7", "movie"),
    // Фільми
    ("175", "movie"),
    ("147", "movie"),
    ("12", "movie"),
    ("13", "movie"),
    ("174", "movie"),
    // Українські серіали
    ("38", "serial"),
    ("8", "serial"),
    // Серіали
    ("152", "serial"),
    ("44", "serial"),
    ("14", "serial"),
    // Українські мультфільми
    ("35", "multfilm"),
    ("5", "multfilm"),
    // Мультфільми
    ("155", "multfilm"),
    ("41", "multfilm"),
    ("10", "multfilm"),
    // Українські мультсеріали
    ("36", "multserial"),
    ("6", "multserial"),
    // Мультсеріали
    ("43", "multserial"),
    ("11", "multserial"),
    // Аніме
    ("16", "anime"),
    // Документальні
    ("39", "documovie"),
    ("9", "documovie"),
    ("157", "documovie"),
    ("42", "documovie"),
    ("15", "documovie"),
];

/// Тип записей раздела; раздела нет в списке — `None` (записи без `types`).
fn category_types(id: &str) -> Option<&'static str> {
    CATEGORIES.iter().find(|(c, _)| *c == id).map(|(_, t)| *t)
}

static ROW: LazyLock<Regex> = LazyLock::new(|| re(r#"(?is)<tr id="tr-(\d+)".*?</tr>"#));
static TITLE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)class="torTopic[^"]*"><b>([^<]+)</b>"#));
static MAGNET: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)href="(magnet:\?[^"]+)""#));
static DL: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)href="\.?/?dl\.php\?id=(\d+)""#));
static SEED: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)seedmed[^>]*><b>(\d+)</b>"));
static LEECH: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)leechmed[^>]*><b>(\d+)</b>"));
static SIZE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)>([0-9.,]+)\s*&nbsp;(GB|MB|TB)<"));
static SIZE_ALT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)([0-9.,]+)\s*(GB|MB|TB|ГБ|МБ|ТБ)\b"));
static LAST_POST: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<ul class="last_post[^"]*">.*?<a[^>]*>([^<]+)</a>"#));
static YEAR_PAREN: LazyLock<Regex> = LazyLock::new(|| re(r"\((\d{4})\)"));
static NAME_PART: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s*/\s*"));
static HAS_LATIN: LazyLock<Regex> = LazyLock::new(|| re("[A-Za-z]"));
static NO_LATIN: LazyLock<Regex> = LazyLock::new(|| re("^[^A-Za-z]+$"));
static BTIH: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)btih:([A-Fa-f0-9]{40}|[A-Z2-7]{32})"));
static CLEAN_META: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(2160p|1080p|720p|480p|WEB-?DL|WEB-?Rip|BDRip|BDRemux|HDRip|BluRay|BRRip|DVDRip|HDTV|x264|x265|h\.?264|h\.?265|hevc|avc|aac|ac3|dts|ddp?\d\.\d|vc-?1)\b",
    )
});
static SEASON: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?:^|\s)(Сезон|Season)\s*\d+.*$"));
static SXXEXX: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(S\d{1,2}|E\d{1,2}|S\d{1,2}E\d{1,2})\b"));
static YEAR_STRIP: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s*\((19|20)\d{2}(-\d{4})?\)"));
static HDR: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bhdr\b|hdr10"));
static QUALITY_2160: LazyLock<Regex> = LazyLock::new(|| re("(?i)(2160p|4k|uhd)"));
static BRACKETS: LazyLock<Regex> = LazyLock::new(|| re(r"[\[\]|]"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s{2,}"));
static DATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(\d{1,2})\s+(\S+)\s+(\d{4}),\s*(\d{1,2}):(\d{2})"));
static TOPIC_ID: LazyLock<Regex> = LazyLock::new(|| re(r"tr-(\d+)"));
static PAGER: LazyLock<Regex> = LazyLock::new(|| re(r"f=\d+&(?:amp;)?start=(\d+)\.html"));

/// Месяцы в датах списка; `і` бывает и латинской `i`.
const MONTHS: [(&str, i64); 14] = [
    ("січ", 1),
    ("сiч", 1),
    ("лют", 2),
    ("бер", 3),
    ("кві", 4),
    ("квi", 4),
    ("тра", 5),
    ("чер", 6),
    ("лип", 7),
    ("сер", 8),
    ("вер", 9),
    ("жов", 10),
    ("лис", 11),
    ("гру", 12),
];

/// `loggedOut`: страница отдана гостю. С двух сторон намеренно: меню
/// аккаунта («Вийти») должно отсутствовать, а ссылка на вход — быть.
/// Проверка только одной стороны превратила бы переименованный выход в
/// повторный вход на каждой странице или приняла бы за гостевую любую
/// страницу со ссылкой на `login.php`.
pub fn logged_out(body: &str) -> bool {
    !body.contains("Вийти") && body.contains("login.php")
}

pub struct Parser {
    ctx: Arc<Ctx>,
    /// Один флаг на `parse` и `parsealltask`: иначе обход по расписанию раз в
    /// несколько минут шёл бы одновременно с многочасовым полным обходом, по
    /// одной сессии и одному пути повторного входа.
    busy: AtomicBool,
    latest: AtomicBool,
    tasks: Mutex<Tasks>,
    /// Кука входа и когда её получили.
    session: Mutex<Option<(String, SystemTime)>>,
    gate: LoginGate,
}

/// Строки, найденные на странице, и подпись страницы: адреса первых пяти.
/// Одинаковая подпись подряд значит, что сайт отдал ту же страницу.
pub type Page = (Vec<Torrent>, String);

impl Parser {
    pub fn new(ctx: Arc<Ctx>) -> Parser {
        Parser::with_gate(ctx, LoginGate::new(TRACKER))
    }

    /// Свои окна входа — для тестов.
    pub fn with_gate(ctx: Arc<Ctx>, gate: LoginGate) -> Parser {
        let tasks =
            cycle::load_tasks(&cycle::tasks_path(&ctx.data_dir, TRACKER)).unwrap_or_default();
        let p = Parser {
            ctx,
            busy: AtomicBool::new(false),
            latest: AtomicBool::new(false),
            tasks: Mutex::new(tasks),
            session: Mutex::new(None),
            gate,
        };
        let (saved, saved_at) = p.ctx.fetcher.sessions().load_auth(&p.domain());
        if let Some(at) = saved_at
            && !saved.is_empty()
        {
            let age = SystemTime::now().duration_since(at).unwrap_or_default();
            if age < SESSION_TTL {
                *p.lock_session() = Some((saved, at));
                tracing::info!(
                    "mazepa: loaded saved cookie from disk (age={})",
                    ulov_fetch::go_duration(age)
                );
            }
        }
        p
    }

    fn settings(&self) -> TrackerSettings {
        self.ctx.config().trackers.mazepa.clone()
    }

    fn host(&self) -> String {
        self.settings().host.trim_end_matches('/').to_string()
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

    /// `takeLogin`: вход и кука сессии. Причины отказа разные — не настроено,
    /// пароль отвергнут, сеть, — и ошибка их называет.
    async fn take_login(&self) -> Result<(), CronError> {
        let ts = self.settings();
        let host = ts.host.trim_end_matches('/');
        if host.is_empty() {
            return Err(CronError::not_authorized("mazepa: host is not configured"));
        }
        if ts.login.u.trim().is_empty() {
            return Err(CronError::not_authorized("mazepa: login is not configured"));
        }
        // url.Values.Encode: ключи по алфавиту.
        let form = [
            ("autologin", "on"),
            ("login", "Увійти"),
            ("login_password", ts.login.p.as_str()),
            ("login_username", ts.login.u.as_str()),
            ("redirect", "/index.php"),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={}", gourl::query_escape(v.as_bytes())))
        .collect::<Vec<_>>()
        .join("&");
        let opts = FetchOptions {
            method: "POST".into(),
            body: form.into_bytes(),
            content_type: "application/x-www-form-urlencoded".into(),
            no_redirect: true,
            ..FetchOptions::default()
        };
        let res = self
            .ctx
            .fetcher
            .request(&format!("{host}/login.php"), &ts, opts)
            .await
            .map_err(|e| CronError::new(format!("mazepa: login POST failed: {e}")))?;
        let cookie = res
            .set_cookies()
            .iter()
            .map(|line| line.split(';').next().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        if !cookie.contains("bb_") {
            // Только имена: в таком ответе обычно приходит свежая сессия.
            tracing::info!(
                "mazepa: login FAILED status={} cookies set: [{}]",
                res.status,
                cookie_names(&[&cookie])
            );
            return Err(CronError::not_authorized(format!(
                "mazepa: login refused (status {}, no bb_ cookie)",
                res.status
            )));
        }
        *self.lock_session() = Some((cookie.clone(), SystemTime::now()));
        self.ctx
            .fetcher
            .sessions()
            .save_auth(&self.domain(), &cookie);
        tracing::info!("mazepa: login OK, got bb_session");
        Ok(())
    }

    /// `ensureLogin`: входит, если годной сессии нет. Единственная точка входа,
    /// и её можно звать посреди обхода: когда проверка была скопирована в
    /// каждую операцию, до неё нельзя было дойти, раз обход уже шёл.
    pub async fn ensure_login(&self) -> Result<(), CronError> {
        if self.session_cookie().is_some() {
            return Ok(());
        }
        self.gate.hold_off()?;
        self.gate.note(self.take_login().await)
    }

    /// `invalidateCookie`: забыть куку в памяти и на диске. Паузу после отказа
    /// не снимает: пауза, которую может снять страничный путь, — не пауза.
    /// Снимает её только удачный вход.
    pub fn invalidate_cookie(&self) {
        *self.lock_session() = None;
        self.ctx.fetcher.sessions().delete_auth(&self.domain());
    }

    /// Настройки трекера с кукой входа вместо `cookie` из конфига.
    fn with_session(&self) -> TrackerSettings {
        let mut ts = self.settings();
        if let Some(c) = self.session_cookie() {
            ts.cookie = c;
        }
        ts
    }

    /// `httpGet`: страница с кукой входа. 403 — ошибка, другие коды — тело как есть.
    async fn http_get(&self, url: &str) -> Result<String, CronError> {
        let res = self
            .ctx
            .fetcher
            .get(url, &self.with_session())
            .await
            .map_err(|e| CronError::new(e.to_string()))?;
        if res.status == 403 {
            return Err(CronError::new("mazepa: 403 Forbidden"));
        }
        Ok(res.text())
    }

    fn forum_url(host: &str, cat: &str, start: i64) -> String {
        format!("{host}/viewforum.php?f={cat}&start={start}")
    }

    /// `parseForumPage`: строки страницы списка.
    ///
    /// Гостевая страница — не «тут ничего нет»: сессия восстанавливается и
    /// страница запрашивается ещё раз; не помогло — отказ авторизации.
    pub async fn parse_forum_page(
        &self,
        url: &str,
        types: Option<&str>,
        host: &str,
    ) -> Result<Page, CronError> {
        let mut body = self.http_get(url).await?;
        if body.is_empty() {
            // Не тихий ноль: пустое тело — неудачный запрос, иначе вызывающий
            // засчитал бы страницу пройденной.
            return Err(CronError::new(format!(
                "mazepa: {url} returned an empty body"
            )));
        }
        if !self.settings().login.u.is_empty() && logged_out(&body) {
            tracing::info!("mazepa: {url} served to a guest — re-authenticating");
            self.invalidate_cookie();
            self.ensure_login().await?;
            body = self.http_get(url).await?;
            if body.is_empty() || logged_out(&body) {
                return Err(CronError::not_authorized(format!(
                    "mazepa: {url} still served to a guest after a fresh login"
                )));
            }
            tracing::info!("mazepa: re-login recovered {url}");
        }

        let now = gotime::format_rfc3339_nano(GoTime::now());
        let mut out = Vec::new();
        for block in ROW.find_iter(&body).map(|m| m.as_str()) {
            let Some(tid) = TOPIC_ID.captures(block).map(|c| c[1].to_string()) else {
                continue;
            };
            let Some(raw_title) = TITLE.captures(block).map(|c| c[1].to_string()) else {
                continue;
            };
            if raw_title.trim().is_empty() {
                continue;
            }
            let title = html_unescape(&raw_title).trim().to_string();
            let (name, original, year) = parse_names_advanced(&title);
            let topic_url = format!("{host}/viewtopic.php?t={tid}");

            // Magnet — сначала из строки, потом из базы, и только потом
            // скачиванием: обход по расписанию раз за разом читает одни и те
            // же первые страницы.
            let mut magnet = MAGNET
                .captures(block)
                .map(|c| normalize_magnet(&html_unescape(&c[1])))
                .unwrap_or_default();
            if magnet.is_empty() {
                magnet = self.stored_magnet(&name, &original, &topic_url).await;
            }
            if magnet.is_empty()
                && let Some(c) = DL.captures(block)
            {
                magnet = self.magnet_from_attachment(host, &c[1]).await;
            }
            if magnet.is_empty() {
                continue;
            }

            let create_time = LAST_POST
                .captures(block)
                .and_then(|c| parse_mazepa_date(&c[1]))
                .map_or_else(|| now.clone(), gotime::format_rfc3339_nano);
            let record = TorrentRecord {
                tracker_name: TRACKER.into(),
                types: types.map(|t| vec![t.to_string()]).unwrap_or_default(),
                url: topic_url,
                title: title.clone(),
                name: name.clone(),
                original_name: first_non_empty(&[&original, &name]).to_string(),
                magnet,
                size_name: parse_size_name(block),
                quality: quality_of(&title),
                video_type: if HDR.is_match(&title) { "hdr" } else { "sdr" }.into(),
                sid: capture_int(&SEED, block),
                pir: capture_int(&LEECH, block),
                create_time,
                update_time: now.clone(),
                relased: year,
                search_name: search_name(&name),
                search_orig: search_name(first_non_empty(&[&original, &name])),
                ..TorrentRecord::default()
            };
            out.push(record.to_map());
        }
        let sig: String = out
            .iter()
            .take(5)
            .map(|t| format!("{},", t.get("url").and_then(|v| v.as_str()).unwrap_or("")))
            .collect();
        Ok((out, sig))
    }

    /// `storedMagnet`: magnet, уже сохранённый для этой темы.
    async fn stored_magnet(&self, name: &str, original: &str, topic_url: &str) -> String {
        let key = ulov_filedb::name_to_hash(name, first_non_empty(&[original, name]));
        if key == ":" || key.trim().is_empty() {
            return String::new();
        }
        let db = self.ctx.db.clone();
        let url = topic_url.to_string();
        tokio::task::spawn_blocking(move || {
            let bucket = db.open_read_or_empty(&key).ok()?;
            let rec = bucket.get(&url)?.as_ref()?;
            rec.get("magnet")?.as_str().map(normalize_magnet)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
    }

    /// `magnetFromAttachment`: magnet из `.torrent` строки, без адресов трекеров.
    async fn magnet_from_attachment(&self, host: &str, id: &str) -> String {
        if id.trim().is_empty() {
            return String::new();
        }
        let url = format!("{}/dl.php?id={id}", host.trim_end_matches('/'));
        let res = self.ctx.fetcher.get(&url, &self.with_session()).await;
        let data = match res {
            Ok(r) if r.status == 200 && !r.body.is_empty() => r.body,
            Ok(r) => {
                tracing::info!("mazepa: attachment {id} fetch failed status={}", r.status);
                return String::new();
            }
            Err(e) => {
                tracing::info!("mazepa: attachment {id} fetch failed status=0 err={e}");
                return String::new();
            }
        };
        // dl.php отвечает 200 со страницей вместо 403 и 404. Удалённый файл и
        // потерянная сессия выглядят одинаково, а путать их — искать не ту ошибку.
        if data[0] != b'd' {
            let page = String::from_utf8_lossy(&data);
            if page.contains("login.php") && !page.contains("Вийти") {
                tracing::info!("mazepa: attachment {id} — not logged in, invalidating session");
                self.invalidate_cookie();
            } else if page.contains("Файл відсутній") || page.contains("більше не існує")
            {
                tracing::info!("mazepa: attachment {id} no longer on the server — skipping");
            } else {
                tracing::info!(
                    "mazepa: attachment {id} returned HTML, not a torrent ({} bytes)",
                    data.len()
                );
            }
            return String::new();
        }
        match torrent_to_magnet_no_trackers(&data) {
            Ok(m) => {
                self.ctx.fixed_pause(ATTACHMENT_PAUSE).await;
                m
            }
            Err(e) => {
                tracing::info!("mazepa: attachment {id} decode failed: {e}");
                String::new()
            }
        }
    }

    async fn save(&self, torrents: Vec<Torrent>) -> Result<crate::Saved, CronError> {
        let log = self.settings().log;
        self.ctx.save(TRACKER, log, torrents).await
    }

    fn save_tasks(&self, tasks: &Tasks) -> Result<(), CronError> {
        cycle::save_tasks(&cycle::tasks_path(&self.ctx.data_dir, TRACKER), tasks)
            .map_err(|e| CronError::new(e.to_string()))
    }

    /// `Parse`: все страницы всех разделов, пока страница не пуста и не
    /// повторяет предыдущую. Любая ошибка останавливает обход.
    pub async fn parse(&self) -> Result<ParseResult, (ParseResult, CronError)> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok(ParseResult::with_status("work"));
        };
        let host = self.host();
        if host.is_empty() {
            return Ok(ParseResult::with_status("config missing"));
        }
        if let Err(e) = self.ensure_login().await {
            return Err((ParseResult::with_status(STATUS_WORK_LOGIN), e));
        }
        let mut res = ParseResult::with_status("ok");
        for (cat, ty) in CATEGORIES {
            let mut start = 0;
            let mut last_sig = String::new();
            loop {
                let url = Self::forum_url(&host, cat, start);
                let (items, sig) = match self.parse_forum_page(&url, Some(ty), &host).await {
                    Ok(v) => v,
                    Err(e) => return Err((res, e)),
                };
                if items.is_empty() || sig == last_sig {
                    break;
                }
                last_sig = sig;
                res.fetched += items.len();
                match self.save(items).await {
                    Ok(s) => res.add(s),
                    Err(e) => return Err((res, e)),
                }
                start += ROWS_PER_PAGE;
                self.ctx.fixed_pause(PAGE_PAUSE).await;
            }
        }
        tracing::info!(
            "mazepa: done fetched={} added={} skipped={} failed={}",
            res.fetched,
            res.added,
            res.skipped,
            res.failed
        );
        Ok(res)
    }

    /// `UpdateTasksParse`: страницы разделов до последней в пейджере первой
    /// страницы. Страницы за последней убираются.
    pub async fn update_tasks_parse(&self) -> Result<Tasks, CronError> {
        self.ensure_login().await?;
        let host = self.host();
        let mut found = Vec::new();
        for (cat, _) in CATEGORIES {
            let Ok(body) = self.http_get(&Self::forum_url(&host, cat, 0)).await else {
                continue;
            };
            let max_start = PAGER
                .captures_iter(&body)
                .filter_map(|c| c[1].parse::<i64>().ok())
                .fold(0, i64::max);
            found.push((cat, max_start / ROWS_PER_PAGE));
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
                    "mazepa: updatetasksparse cat={cat} maxPage={max_page} pruned={pruned} remaining={}",
                    merged.len()
                );
            }
            tasks.insert(cat.to_string(), merged);
        }
        self.save_tasks(&tasks)?;
        Ok(tasks.clone())
    }

    /// `settle`: итог страницы в цикле. Неудача тратит бюджет страницы, чтобы
    /// навсегда сломанная страница не держала цикл открытым.
    fn settle(&self, c: &Cycle, cat: &str, page: i64, ok: bool) {
        let mut tasks = self.lock_tasks();
        if let Some(list) = tasks.get_mut(cat) {
            for t in list.iter_mut().filter(|t| t.page == page) {
                if cycle::note_attempt(TRACKER, t, Some(c), ok) && ok {
                    t.mark_today();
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
                t.mark_today();
            }
        }
        self.save_tasks(&tasks)
    }

    /// `ParseAllTask`: все страницы задач, не пройденные в текущем цикле
    /// (`force` — все подряд). Отказ авторизации останавливает обход.
    pub async fn parse_all_task(&self, force: bool) -> Result<String, CronError> {
        let Some(_busy) = RunFlag::try_take(&self.busy) else {
            return Ok("work".into());
        };
        let empty = self.lock_tasks().is_empty();
        self.ensure_login().await?;
        if empty {
            tracing::info!("mazepa: parsealltask — tasks empty, running updatetasksparse first");
            self.update_tasks_parse().await?;
        }
        let host = self.host();
        let path = cycle::cycle_path(&self.ctx.data_dir, TRACKER);
        let (cycle, pending_at_start, total, snapshot) = {
            let mut tasks = self.lock_tasks();
            let (c, pending) = cycle::begin_cycle(&path, &mut tasks, true);
            let total = cycle::slots_from_map(&mut tasks).0.len();
            if pending != total {
                let _ = self.save_tasks(&tasks);
            }
            (c, pending, total, tasks.clone())
        };
        let total_pages: usize = snapshot.values().map(Vec::len).sum();
        let delay = self.settings().parse_delay;

        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &snapshot {
            let types = category_types(cat);
            for task in list {
                if !force && !cycle::pending_in_cycle(task, Some(&cycle)) {
                    continue;
                }
                self.ctx.delay(delay).await;
                let url = Self::forum_url(&host, cat, task.page * ROWS_PER_PAGE);
                let items = match self.parse_forum_page(&url, types, &host).await {
                    Ok((items, _)) => items,
                    Err(e) if e.not_authorized => {
                        // Неавторизованная страница не виновата: бюджет цикла
                        // не тратится, а остальные упадут так же.
                        tracing::info!(
                            "mazepa: parsealltask stopped at cat={cat} page={} after {processed}/{total_pages} pages: {e}",
                            task.page
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "mazepa: parsealltask cat={cat} page={} error: {e}",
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
                        "mazepa: parsealltask cat={cat} page={} empty (marking today)",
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
                            "mazepa: parsealltask cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "mazepa: parsealltask cat={cat} page={} fetched={n} added={} skipped={} failed={}",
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
            "mazepa: parsealltask done processed={processed}/{total_pages} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
            sum.fetched,
            sum.added,
            sum.updated,
            sum.skipped,
            sum.failed
        );
        tracing::info!(
            "mazepa: parsealltask cycle={} pending={pending_at_start}->{pending_left}/{total}",
            cycle.cycle_id
        );
        Ok(format!(
            "fetched={} added={} skipped={} failed={}",
            sum.fetched, sum.added, sum.skipped, sum.failed
        ))
    }

    /// `ParseLatest`: первые `pages` страниц каждого раздела (по умолчанию 5).
    /// Ответ — `<раздел> - <страница>` по строке на страницу с раздачами.
    pub async fn parse_latest(&self, pages: i64) -> Result<String, CronError> {
        let Some(_latest) = RunFlag::try_take(&self.latest) else {
            return Ok("work".into());
        };
        let pages = if pages <= 0 { 5 } else { pages };
        let mut snapshot = self.lock_tasks().clone();
        if snapshot.is_empty() {
            self.update_tasks_parse().await?;
            snapshot = self.lock_tasks().clone();
        }
        self.ensure_login().await?;
        let host = self.host();
        let delay = self.settings().parse_delay;
        let mut lines = Vec::new();
        let (mut processed, mut errs) = (0, 0);
        let mut sum = ParseResult::default();
        for (cat, list) in &mut snapshot {
            let types = category_types(cat);
            list.sort_by_key(|t| t.page);
            for task in list
                .iter()
                .take(usize::try_from(pages).unwrap_or(usize::MAX))
            {
                self.ctx.delay(delay).await;
                let url = Self::forum_url(&host, cat, task.page * ROWS_PER_PAGE);
                let items = match self.parse_forum_page(&url, types, &host).await {
                    Ok((items, _)) => items,
                    Err(e) if e.not_authorized => {
                        tracing::info!(
                            "mazepa: parselatest stopped at cat={cat} page={} after {processed} pages: {e}",
                            task.page
                        );
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::info!(
                            "mazepa: parselatest cat={cat} page={} error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                processed += 1;
                if items.is_empty() {
                    tracing::info!(
                        "mazepa: parselatest cat={cat} page={} empty (marking today)",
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
                            "mazepa: parselatest cat={cat} page={} save error: {e}",
                            task.page
                        );
                        errs += 1;
                        continue;
                    }
                };
                sum.fetched += n;
                sum.add(s);
                tracing::info!(
                    "mazepa: parselatest cat={cat} page={} fetched={n} added={} skipped={} failed={}",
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
            "mazepa: parselatest done processed={processed} fetched={} added={} updated={} skipped={} failed={} errors={errs}",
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

/// `strconv.Atoi` по строке из цифр: переполнение — предел, как в Go.
fn atoi(digits: &str) -> i64 {
    digits.parse().unwrap_or(i64::MAX)
}

fn capture_int(re: &Regex, block: &str) -> i64 {
    re.captures(block).map_or(0, |c| atoi(&c[1]))
}

fn quality_of(title: &str) -> i64 {
    if QUALITY_2160.is_match(title) {
        2160
    } else if title.contains("1080p") {
        1080
    } else if title.contains("720p") {
        720
    } else {
        480
    }
}

/// `normalizeMagnet`: только infohash — `magnet:?xt=urn:btih:<hash>`.
pub fn normalize_magnet(raw: &str) -> String {
    let raw = html_unescape(raw);
    BTIH.captures(&raw)
        .map(|c| format!("magnet:?xt=urn:btih:{}", &c[1]))
        .unwrap_or_default()
}

/// `parseSizeName`: `37.24 GB` из строки списка.
pub fn parse_size_name(block: &str) -> String {
    SIZE.captures(block)
        .or_else(|| SIZE_ALT.captures(block))
        .map(|c| format!("{} {}", c[1].trim(), c[2].trim()))
        .unwrap_or_default()
}

/// `parseMazepaDate`: `19 Лип 2026, 19:45` (UTC). «Сьогодні 13:28» и прочее — `None`.
pub fn parse_mazepa_date(text: &str) -> Option<GoTime> {
    let text = html_unescape(text.trim());
    let m = DATE.captures(&text)?;
    let day = atoi(&m[1]);
    let month_raw = gostr::to_lower(m[2].trim());
    let year = atoi(&m[3]);
    let (hour, minute) = (atoi(&m[4]), atoi(&m[5]));
    let month = MONTHS.iter().find(|(k, _)| *k == month_raw)?.1;
    if day == 0 || year == 0 {
        return None;
    }
    crate::godate::date(year, month, day, hour, minute, &TimeZone::UTC)
}

/// `parseNamesAdvanced`: (имя, оригинальное имя, год) из заголовка
/// `Тенет / Tenet (2020) BDRemux 1080p`. Имя — первая часть без латиницы,
/// оригинал — последняя с латиницей.
pub fn parse_names_advanced(title: &str) -> (String, String, i64) {
    if title.trim().is_empty() {
        return (String::new(), String::new(), 0);
    }
    let year = YEAR_PAREN.captures(title).map_or(0, |c| atoi(&c[1]));
    let before_year = match YEAR_PAREN.find(title) {
        Some(m) => title[..m.start()].trim(),
        None => title,
    };
    let cleaned: Vec<&str> = NAME_PART
        .split(before_year)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if cleaned.is_empty() {
        return (title.to_string(), title.to_string(), year);
    }
    let mut original = cleaned
        .iter()
        .rev()
        .find(|p| HAS_LATIN.is_match(p))
        .copied()
        .unwrap_or("");
    let name = cleaned
        .iter()
        .find(|p| NO_LATIN.is_match(p))
        .copied()
        .unwrap_or(cleaned[0]);
    if original.is_empty() {
        original = name;
    }
    (clean_title(name), clean_title(original), year)
}

/// `cleanTitle`: без года, сезона, `S01E02` и пометок качества.
pub fn clean_title(title: &str) -> String {
    if title.is_empty() {
        return String::new();
    }
    let t = YEAR_STRIP.replace_all(title, "");
    let t = SEASON.replace_all(&t, "");
    let t = SXXEXX.replace_all(&t, "");
    let t = CLEAN_META.replace_all(&t, "");
    let t = BRACKETS.replace_all(&t, " ");
    let t = SPACES.replace_all(&t, " ");
    t.trim().to_string()
}

#[cfg(test)]
#[path = "mazepa_tests.rs"]
mod tests;
