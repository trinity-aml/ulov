//! Встроенный планировщик — порт `background/scheduler.go` jacred-go.
//!
//! Выполняет задания файла расписания (`crontab`) внутри процесса, чтобы
//! установке не нужен был системный cron:
//! - задание уходит GET-запросом на свой же адрес, а не вызовом парсера:
//!   итоги запусков (`tracker_runs.json`, страница `/trackers`) пишет маршрут
//!   `/cron/*`, и запуск по расписанию ничем не отличается от `curl`;
//! - файл тот же, что у системного cron и у страницы `/schedule`;
//! - по умолчанию выключен (`scheduler: false`): иначе вместе с системным cron
//!   каждое задание шло бы дважды.
//!
//! Годится только одна форма строки — `<расписание> curl [-флаги] "<адрес>"`, и
//! ничего не уходит в оболочку. Включён ли планировщик, смотрится каждую минуту
//! по живому конфигу: переключатель в настройках действует без перезапуска.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::watch;
use ulov_config::Config;
use ulov_cron::goregex;
use ulov_filedb::gourl::Url;

use crate::crontab::{self, Schedule};

/// `jobLineRe`.
static JOB_LINE: LazyLock<Regex> = LazyLock::new(|| {
    goregex::re(
        r#"^(\S+)\s+(\S+)\s+(\S+)\s+(\S+)\s+(\S+)\s+curl\s+((?:-[a-zA-Z]+\s+)*)["']([^"']+)["']\s*$"#,
    )
});

/// Одно задание (`job`). Счётчики живут до перечитывания файла.
pub(crate) struct Job {
    line: i64,
    spec: String,
    url: String,
    schedule: Schedule,
    running: AtomicBool,
    runs: AtomicI64,
    skips: AtomicI64,
}

#[derive(Default)]
struct Loaded {
    jobs: Option<Vec<Arc<Job>>>,
    modified: Option<SystemTime>,
    size: u64,
}

pub struct Scheduler {
    path: PathBuf,
    /// Как путь показывается в логе (как в конфиге).
    shown: String,
    base_url: String,
    /// Живой конфиг: включён ли планировщик и ключи своего сервера.
    config: Box<dyn Fn() -> Arc<Config> + Send + Sync>,
    client: wreq::Client,
    loaded: Mutex<Loaded>,
}

/// `parseCrontab`: задания и предупреждения. Пустые строки и строки с `#`
/// пропускаются молча.
fn parse_crontab(data: &[u8]) -> (Vec<Arc<Job>>, Vec<String>) {
    let mut jobs = Vec::new();
    let mut warnings = Vec::new();
    let (lines, err) = crontab::scan_lines(data);
    for (i, raw) in lines.into_iter().enumerate() {
        let n = i as i64 + 1;
        let raw = ulov_cron::gojson::go_lossy_utf8(raw);
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(m) = JOB_LINE.captures(line) else {
            warnings.push(format!(
                "line {n} is not a `<schedule> curl \"<url>\"` job, ignoring: {line}"
            ));
            continue;
        };
        let fields: Vec<&str> = (1..=5)
            .map(|k| m.get(k).map_or("", |g| g.as_str()))
            .collect();
        let schedule = match crontab::parse_schedule(&fields) {
            Ok(s) => s,
            Err(e) => {
                warnings.push(format!("line {n}: {e}, ignoring"));
                continue;
            }
        };
        jobs.push(Arc::new(Job {
            line: n,
            spec: fields.join(" "),
            url: m[7].to_string(),
            schedule,
            running: AtomicBool::new(false),
            runs: AtomicI64::new(0),
            skips: AtomicI64::new(0),
        }));
    }
    if let Some(e) = err {
        warnings.push(format!("read error: {e}"));
    }
    (jobs, warnings)
}

/// `took`: длительность для лога, до секунды — с точностью до миллисекунды.
fn took(start: Instant) -> String {
    took_of(start.elapsed())
}

fn took_of(d: Duration) -> String {
    if d >= Duration::from_secs(1) {
        return ulov_fetch::go_duration(d);
    }
    // `Round(time.Millisecond).String()`: 0 — «0s», 999,6 мс — «1s».
    match (d.as_nanos() + 500_000) / 1_000_000 {
        0 => "0s".into(),
        1000 => "1s".into(),
        ms => format!("{ms}ms"),
    }
}

impl Scheduler {
    /// `NewScheduler`: задания из `path` (`shown` — как он записан в конфиге),
    /// запросы — на `base` (свой адрес).
    pub fn new(
        path: impl Into<PathBuf>,
        shown: impl Into<String>,
        base: &str,
        config: impl Fn() -> Arc<Config> + Send + Sync + 'static,
    ) -> Arc<Scheduler> {
        Arc::new(Scheduler {
            path: path.into(),
            shown: shown.into(),
            base_url: base.trim_end_matches('/').to_string(),
            config: Box::new(config),
            // Без таймаута: обход cron законно идёт часами; от второй копии
            // защищает флаг задания, а не часы. Без системного прокси: задания
            // идут на свой адрес, а `ProxyFromEnvironment` Go loopback не
            // проксирует.
            client: wreq::Client::builder()
                .redirect(wreq::redirect::Policy::limited(10))
                .no_proxy()
                .build()
                .expect("HTTP-клиент без TLS-настроек"),
            loaded: Mutex::new(Loaded::default()),
        })
    }

    fn loaded(&self) -> std::sync::MutexGuard<'_, Loaded> {
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn job_count(&self) -> usize {
        self.loaded().jobs.as_ref().map_or(0, Vec::len)
    }

    /// `Run`: раз в минуту, в начале минуты, до остановки. Идёт и выключенным,
    /// ничего не запуская: так его можно включить без перезапуска.
    pub async fn run(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        if let Err(e) = self.reload() {
            tracing::warn!("scheduler: {e}");
        }
        let mut was_on = (self.config)().scheduler;
        if was_on {
            tracing::info!(
                "scheduler: {} job(s) from {}, firing against {}",
                self.job_count(),
                self.shown,
                self.base_url
            );
        }
        loop {
            let now = Timestamp::now();
            let next = (now.as_second().div_euclid(60) + 1) * 60;
            let wait = Duration::from_nanos(
                u64::try_from(i128::from(next) * 1_000_000_000 - now.as_nanosecond()).unwrap_or(0),
            );
            tokio::select! {
                _ = stop.changed() => return,
                _ = tokio::time::sleep(wait) => {}
            }
            if *stop.borrow() {
                return;
            }
            let on = (self.config)().scheduler;
            if on != was_on {
                if on {
                    tracing::info!(
                        "scheduler: enabled, {} job(s) from {}",
                        self.job_count(),
                        self.shown
                    );
                } else {
                    tracing::info!(
                        "scheduler: disabled, nothing will fire until it is turned back on"
                    );
                }
                was_on = on;
            }
            if !on {
                continue;
            }
            if let Err(e) = self.reload() {
                tracing::warn!("scheduler: reload failed, keeping the previous jobs: {e}");
            }
            self.tick(Timestamp::now(), &TimeZone::system(), &stop);
        }
    }

    /// `tick`: запустить задания, чьё расписание подходит к `now`. Задание,
    /// которое ещё идёт (`parsealltask` идёт часами, а стоит каждые несколько
    /// минут), не запускается снова, а считается пропущенным.
    pub(crate) fn tick(
        self: &Arc<Self>,
        now: Timestamp,
        tz: &TimeZone,
        stop: &watch::Receiver<bool>,
    ) {
        let jobs = self.loaded().jobs.clone().unwrap_or_default();
        for job in jobs {
            if !job.schedule.matches(now, tz) {
                continue;
            }
            if job
                .running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                job.skips.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            let me = self.clone();
            let mut stop = stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    // Остановка: запрос бросается, как у Go с отменённым контекстом.
                    _ = stop.wait_for(|s| *s) => {}
                    _ = me.fire(&job) => {}
                }
                job.running.store(false, Ordering::SeqCst);
            });
        }
    }

    /// Адрес — этот же сервер: ключи чужому хосту не уходят.
    fn is_own(&self, u: &Url) -> bool {
        let own = Url::parse(&self.base_url).expect("свой адрес");
        let host = |u: &Url| {
            String::from_utf8_lossy(&u.host)
                .to_ascii_lowercase()
                .replace("localhost:", "127.0.0.1:")
        };
        host(u) == host(&own)
    }

    async fn fire(&self, job: &Job) {
        let started = Instant::now();
        let url = if job.url.starts_with('/') {
            format!("{}{}", self.base_url, job.url)
        } else {
            job.url.clone()
        };
        // Адрес — как его отправил бы Go: `url.Parse`, затем `String()`
        // (пробел в пути — `%20`).
        let target = match Url::parse(&url) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!("scheduler: {url}: {e}");
                return;
            }
        };
        let mut req = self
            .client
            .get(target.to_string())
            .header("User-Agent", "Go-http-client/1.1");
        // Отличие от Go: ключи своему серверу планировщик ставит сам. Там с
        // `apikey` или `devkey` каждое задание без них в адресе получает 401.
        if self.is_own(&target) {
            let cfg = (self.config)();
            for (name, key) in [("X-Api-Key", &cfg.api_key), ("X-Dev-Key", &cfg.dev_key)] {
                if !key.is_empty() {
                    req = req.header(name, key);
                }
            }
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("scheduler: {url} failed after {}: {e}", took(started));
                return;
            }
        };
        let status = resp.status().as_u16();
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while body.len() < 4096 {
            match stream.next().await {
                Some(Ok(chunk)) => body.extend_from_slice(&chunk),
                _ => break,
            }
        }
        body.truncate(4096);
        job.runs.fetch_add(1, Ordering::SeqCst);
        // Сам маршрут уже пишет, что сделал; эта строка — чтобы ошибку можно
        // было связать с расписанием.
        if status >= 400 {
            tracing::warn!(
                "scheduler: {url} answered {status} after {}: {}",
                took(started),
                String::from_utf8_lossy(&body).trim()
            );
        }
    }

    /// `reload`: перечитать файл, если он изменился. Файл без годных заданий
    /// (или пропавший) оставляет прежние: лучше старое расписание, чем никакого.
    pub(crate) fn reload(&self) -> Result<(), String> {
        let (res, warnings) = self.reload_report();
        for w in warnings {
            tracing::warn!("scheduler: {w}");
        }
        res
    }

    /// `reload` с предупреждениями разбора вместо лога.
    fn reload_report(&self) -> (Result<(), String>, Vec<String>) {
        let mut warnings = Vec::new();
        let res = self.reload_into(&mut warnings);
        (res, warnings)
    }

    fn reload_into(&self, warnings: &mut Vec<String>) -> Result<(), String> {
        let meta = std::fs::metadata(&self.path).map_err(|e| {
            format!(
                "cannot read {}: {}",
                self.shown,
                crontab::go_path_error("stat", Path::new(&self.shown), &e)
            )
        })?;
        let modified = meta.modified().ok();
        {
            let g = self.loaded();
            if g.jobs.is_some() && g.modified == modified && g.size == meta.len() {
                return Ok(());
            }
        }
        // Каталог открывается, а читается с ошибкой: как у Go, это
        // предупреждение «read error», а не ошибка открытия.
        let mut file = std::fs::File::open(&self.path)
            .map_err(|e| crontab::go_path_error("open", Path::new(&self.shown), &e))?;
        let mut data = Vec::new();
        let read_err = file.read_to_end(&mut data).err();
        let (jobs, parsed) = parse_crontab(&data);
        warnings.extend(parsed);
        if let Some(e) = read_err {
            warnings.push(format!(
                "read error: {}",
                crontab::go_path_error("read", Path::new(&self.shown), &e)
            ));
        }
        if jobs.is_empty() {
            return Err(format!("{} has no usable jobs", self.shown));
        }
        let mut g = self.loaded();
        // Флаг идущего задания переходит к тому же заданию в новом файле, иначе
        // правка запустила бы вторую копию. Снимается он, когда кончится
        // прежнее (Go проверяет раз в секунду). Счётчики начинаются заново.
        let mut prev: HashMap<String, Arc<Job>> = HashMap::new();
        for j in g.jobs.iter().flatten() {
            prev.insert(format!("{} {}", j.spec, j.url), j.clone());
        }
        for job in &jobs {
            if let Some(old) = prev.get(&format!("{} {}", job.spec, job.url))
                && old.running.load(Ordering::SeqCst)
            {
                job.running.store(true, Ordering::SeqCst);
                let (old, cur) = (old.clone(), job.clone());
                std::thread::spawn(move || {
                    while old.running.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    cur.running.store(false, Ordering::SeqCst);
                });
            }
        }
        g.jobs = Some(jobs);
        g.modified = modified;
        g.size = meta.len();
        Ok(())
    }

    /// `Jobs`: загруженные задания со счётчиками, для `/admin/scheduler`.
    pub(crate) fn jobs(&self) -> Vec<Value> {
        self.loaded()
            .jobs
            .iter()
            .flatten()
            .map(|j| {
                json!({
                    "spec": j.spec, "url": j.url, "line": j.line,
                    "runs": j.runs.load(Ordering::SeqCst),
                    "skipped": j.skips.load(Ordering::SeqCst),
                    "running": j.running.load(Ordering::SeqCst),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn schedule(spec: &str) -> Schedule {
        let f: Vec<&str> = spec.split_whitespace().collect();
        crontab::parse_schedule(&f).unwrap()
    }

    fn job(spec: &str, url: &str) -> Arc<Job> {
        Arc::new(Job {
            line: 1,
            spec: spec.into(),
            url: url.into(),
            schedule: schedule(spec),
            running: AtomicBool::new(false),
            runs: AtomicI64::new(0),
            skips: AtomicI64::new(0),
        })
    }

    #[test]
    fn took_like_go() {
        let ms = Duration::from_millis;
        assert_eq!(took_of(Duration::from_micros(400)), "0s");
        assert_eq!(took_of(Duration::from_micros(1500)), "2ms");
        assert_eq!(took_of(ms(523)), "523ms");
        assert_eq!(took_of(Duration::from_micros(999_600)), "1s");
        assert_eq!(took_of(ms(90_400)), "1m30s");
    }

    /// `TestOnlyCurlJobsAreAccepted`: только `curl` с адресом в кавычках.
    #[test]
    fn only_curl_jobs_are_accepted() {
        let input = r#"
# a comment
*/5 * * * *    curl -s "http://127.0.0.1:9117/cron/rutor/parse"
30 4 * * *     curl -s "http://127.0.0.1:9117/cron/rudub/parse?limit_page=20"

*/5 * * * *    rm -rf /
*/5 * * * *    curl -s http://unquoted/
*/5 * * * *    /bin/sh -c "curl http://x/"
99 * * * *     curl -s "http://x/"
"#;
        let (jobs, warnings) = parse_crontab(input.as_bytes());
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].url, "http://127.0.0.1:9117/cron/rutor/parse");
        assert_eq!(jobs[0].spec, "*/5 * * * *");
        assert_eq!(jobs[0].line, 3);
        assert!(jobs[1].url.contains("limit_page=20"));
        assert_eq!(
            warnings,
            [
                "line 6 is not a `<schedule> curl \"<url>\"` job, ignoring: */5 * * * *    rm -rf /",
                "line 7 is not a `<schedule> curl \"<url>\"` job, ignoring: */5 * * * *    curl -s http://unquoted/",
                "line 8 is not a `<schedule> curl \"<url>\"` job, ignoring: */5 * * * *    /bin/sh -c \"curl http://x/\"",
                "line 9: minute: \"99\" is out of range, ignoring",
            ]
        );
    }

    /// `TestRepoCrontabParses`: `crontab` из корня репозитория разбирается
    /// целиком, и у каждого задания есть обработчик.
    #[test]
    fn the_repo_crontab_parses() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../crontab");
        let (jobs, warnings) = parse_crontab(&std::fs::read(path).unwrap());
        assert!(warnings.is_empty(), "{warnings:?}");
        let tmp = tempfile::tempdir().unwrap();
        let cfg = ulov_config::Config::defaults();
        let cron = ulov_cron::Cron::new(
            cfg.clone(),
            Arc::new(ulov_filedb::Db::new(cfg.clone(), tmp.path())),
            ulov_fetch::Fetcher::new(
                cfg.clone(),
                tmp.path(),
                Arc::new(ulov_fetch::FlareProcess::new(
                    &cfg.flaresolverr_go,
                    tmp.path(),
                )),
            ),
            tmp.path(),
        );
        let mut trackers = std::collections::BTreeSet::new();
        for j in &jobs {
            let url = j.url.strip_prefix("http://127.0.0.1:9117/").unwrap();
            // Регистр пути снимает прослойка сервера.
            let path = url.split('?').next().unwrap().to_lowercase();
            if let Some(route) = path.strip_prefix("cron/") {
                let (tracker, op) = route.split_once('/').unwrap();
                assert!(cron.has_route(tracker, op), "{url}");
                trackers.insert(tracker.to_string());
            } else {
                assert!(["jsondb/save", "stats/refresh"].contains(&&*path), "{url}");
            }
        }
        // Все перенесённые трекеры.
        assert_eq!(trackers.len(), 23, "{trackers:?}");
    }

    async fn site(
        hits: Arc<AtomicUsize>,
        release: watch::Receiver<bool>,
        seen: Arc<Mutex<Vec<String>>>,
    ) -> String {
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let (hits, seen) = (hits.clone(), seen.clone());
            let mut release = release.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                seen.lock().unwrap().push(format!(
                    "{} {} {}",
                    req.method(),
                    req.uri(),
                    req.headers()
                        .get("user-agent")
                        .map(|v| v.to_str().unwrap_or(""))
                        .unwrap_or("")
                ));
                let _ = release.wait_for(|r| *r).await;
                r#"{"status":"ok"}"#
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    async fn wait_until(f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < deadline, "не дождались");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn keyed(api: &str, dev: &str) -> Arc<Config> {
        Arc::new(Config {
            scheduler: true,
            api_key: api.into(),
            dev_key: dev.into(),
            ..Config::defaults()
        })
    }

    fn on() -> Arc<Config> {
        keyed("", "")
    }

    /// Ключи получает только свой сервер, под любым его именем.
    #[tokio::test]
    async fn own_jobs_carry_the_access_keys() {
        async fn echo() -> (String, Arc<Mutex<Vec<String>>>) {
            let seen: Arc<Mutex<Vec<String>>> = Default::default();
            let log = seen.clone();
            let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
                let key = |k| req.headers().get(k).map_or("-", |v| v.to_str().unwrap());
                let line = format!("{} {} {}", req.uri(), key("x-api-key"), key("x-dev-key"));
                log.lock().unwrap().push(line);
                async {}
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("http://{addr}"), seen)
        }
        let (own, seen) = echo().await;
        let (other, foreign) = echo().await;
        let s = Scheduler::new("", "", &own, || keyed("ak", "dk"));
        let port = own.rsplit(':').next().unwrap();
        for url in [
            "/a".to_string(),
            format!("{own}/b"),
            format!("http://LOCALHOST:{port}/c"),
            format!("{other}/d"),
        ] {
            s.fire(&job("* * * * *", &url)).await;
        }
        let s = Scheduler::new("", "", &own, || keyed("", "dk"));
        s.fire(&job("* * * * *", "/e")).await;
        assert_eq!(
            *seen.lock().unwrap(),
            ["/a ak dk", "/b ak dk", "/c ak dk", "/e - dk"]
        );
        assert_eq!(*foreign.lock().unwrap(), ["/d - -"]);
    }

    /// `TestOverlappingRunIsSkipped` и `TestJobFiresOverLoopbackHTTP`: GET на
    /// свой адрес (путь от `base`), идущее задание второй раз не запускается.
    #[tokio::test]
    async fn fires_over_http_and_skips_a_running_job() {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (release_tx, release_rx) = watch::channel(false);
        let base = site(hits.clone(), release_rx, seen.clone()).await;
        let s = Scheduler::new("", "", &format!("{base}/"), on);
        let j = job("* * * * *", "/cron/rutor/parse?limit_page=2");
        let other = job("5 * * * *", "/never");
        s.loaded().jobs = Some(vec![j.clone(), other.clone()]);
        let (_stop_tx, stop) = watch::channel(false);
        let tz = TimeZone::UTC;
        let now = Timestamp::from_second(1_800_000_000).unwrap(); // :00
        s.tick(now, &tz, &stop);
        wait_until(|| hits.load(Ordering::SeqCst) == 1).await;
        s.tick(now, &tz, &stop);
        s.tick(now, &tz, &stop);
        release_tx.send(true).unwrap();
        wait_until(|| !j.running.load(Ordering::SeqCst)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(j.skips.load(Ordering::SeqCst), 2);
        assert_eq!(j.runs.load(Ordering::SeqCst), 1);
        assert_eq!(other.runs.load(Ordering::SeqCst), 0);
        assert_eq!(
            *seen.lock().unwrap(),
            ["GET /cron/rutor/parse?limit_page=2 Go-http-client/1.1"]
        );
        let rows = s.jobs();
        assert_eq!(
            rows[0],
            json!({"spec": "* * * * *", "url": "/cron/rutor/parse?limit_page=2", "line": 1,
                   "runs": 1, "skipped": 2, "running": false})
        );
    }

    /// Остановка бросает идущий запрос и снимает флаг задания.
    #[tokio::test]
    async fn stop_abandons_a_running_request() {
        let hits = Arc::new(AtomicUsize::new(0));
        let (_release_tx, release_rx) = watch::channel(false);
        let base = site(hits.clone(), release_rx, Default::default()).await;
        let s = Scheduler::new("", "", &base, on);
        let j = job("* * * * *", &format!("{base}/x"));
        s.loaded().jobs = Some(vec![j.clone()]);
        let (stop_tx, stop) = watch::channel(false);
        s.tick(
            Timestamp::from_second(1_800_000_000).unwrap(),
            &TimeZone::UTC,
            &stop,
        );
        wait_until(|| hits.load(Ordering::SeqCst) == 1).await;
        stop_tx.send(true).unwrap();
        wait_until(|| !j.running.load(Ordering::SeqCst)).await;
        assert_eq!(j.runs.load(Ordering::SeqCst), 0);
    }

    #[derive(serde::Deserialize)]
    struct Golden {
        config: String,
        crontab1: String,
        crontab2: String,
        crontab3: String,
        steps: Vec<GoldenStep>,
    }

    #[derive(serde::Deserialize, Clone, Debug, PartialEq)]
    struct GoldenStep {
        name: String,
        #[serde(default)]
        err: String,
        #[serde(default)]
        warnings: Vec<String>,
        #[serde(default)]
        jobs: Option<Value>,
        #[serde(default)]
        requests: Vec<String>,
        #[serde(default)]
        method: String,
        #[serde(default)]
        url: String,
        #[serde(default, rename = "reqBody")]
        req_body: String,
        #[serde(default)]
        status: u16,
        #[serde(default)]
        body: String,
    }

    /// Поддельный сайт эталона: пишет каждый запрос, `/slow` ждёт отпуска.
    async fn golden_site(
        requests: Arc<Mutex<Vec<String>>>,
        slow_hit: tokio::sync::mpsc::UnboundedSender<()>,
        release: watch::Receiver<bool>,
    ) -> String {
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let (requests, slow_hit) = (requests.clone(), slow_hit.clone());
            let mut release = release.clone();
            async move {
                let ua = req
                    .headers()
                    .get("user-agent")
                    .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                    .unwrap_or_default();
                requests
                    .lock()
                    .unwrap()
                    .push(format!("{} {} {ua}", req.method(), req.uri()));
                match req.uri().path() {
                    "/slow" => {
                        let _ = slow_hit.send(());
                        let _ = release.wait_for(|r| *r).await;
                    }
                    "/missing" => {
                        return (StatusCode::NOT_FOUND, "  not here  \n").into_response();
                    }
                    "/redirect" => {
                        return (
                            StatusCode::FOUND,
                            [(header::LOCATION, "/landed?from=redirect")],
                        )
                            .into_response();
                    }
                    _ => {}
                }
                r#"{"status":"ok"}"#.into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// Встроенный планировщик и счётчики `/admin/scheduler` против настоящего
    /// `Scheduler` Go (`tests/golden/scheduler.json`, генератор —
    /// `tools/server-golden`, `schedgen`): тот же файл, те же минуты в `tick`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn matches_the_go_scheduler() {
        use crate::{Request, Server, VersionInfo};
        use axum::http::{HeaderMap, Method};
        use ulov_filedb::Db;
        use ulov_filedb::tracks::TracksDb;

        let g: Golden = serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/golden/scheduler.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (slow_tx, mut slow_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = watch::channel(false);
        let fake = golden_site(requests.clone(), slow_tx, release_rx).await;
        let next_run = Regex::new(r#""nextRun":"[^"]*""#).unwrap();
        let mask = |s: &str| {
            next_run
                .replace_all(&s.replace(&fake, "FAKE"), r#""nextRun":"T""#)
                .into_owned()
        };

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        std::fs::write(work.join("init.yaml"), &g.config).unwrap();
        let (cfg, warnings) = ulov_config::parse(&g.config);
        assert!(warnings.is_empty(), "{warnings:?}");
        std::fs::create_dir_all(work.join("sched")).unwrap();
        let path = work.join("sched/crontab");
        let write_crontab =
            |body: &str| std::fs::write(&path, body.replace("FAKE", &fake)).unwrap();
        write_crontab(&g.crontab1);
        let data = work.join("Data");
        std::fs::create_dir_all(data.join("fdb")).unwrap();
        let db = Arc::new(Db::new(cfg.clone(), &data));
        db.rebuild_indexes().unwrap();
        let server = Server::new(
            cfg,
            db,
            Arc::new(TracksDb::new(&data)),
            VersionInfo {
                version: "t".into(),
                git_sha: "t".into(),
                git_branch: "t".into(),
                build_date: "t".into(),
            },
        );
        server.set_work_dir(work);
        let sched = Scheduler::new(&path, "sched/crontab", &format!("{fake}/"), on);
        server.set_scheduler(sched.clone());
        let (_stop_tx, stop) = watch::channel(false);
        let tz = TimeZone::UTC;

        let mut got: Vec<GoldenStep> = Vec::new();
        let jobs_value = |s: &Scheduler| -> Value {
            serde_json::from_str(&mask(&serde_json::to_string(&s.jobs()).unwrap())).unwrap()
        };
        let take_requests = || {
            let mut out: Vec<String> = std::mem::take(&mut *requests.lock().unwrap())
                .iter()
                .map(|r| mask(r))
                .collect();
            out.sort();
            out
        };
        let empty = |name: &str| GoldenStep {
            name: name.into(),
            err: String::new(),
            warnings: Vec::new(),
            jobs: None,
            requests: Vec::new(),
            method: String::new(),
            url: String::new(),
            req_body: String::new(),
            status: 0,
            body: String::new(),
        };
        let reload = |name: &str, got: &mut Vec<GoldenStep>| {
            let (res, warnings) = sched.reload_report();
            let mut st = empty(name);
            st.err = res.err().map(|e| mask(&e)).unwrap_or_default();
            st.warnings = warnings.iter().map(|w| mask(w)).collect();
            st.jobs = Some(jobs_value(&sched));
            got.push(st);
        };
        let settle =
            |s: &Arc<Scheduler>| {
                let s = s.clone();
                async move {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while s.jobs().iter().any(|j| {
                        j["running"] == true && !j["url"].as_str().unwrap().ends_with("/slow")
                    }) {
                        assert!(Instant::now() < deadline, "задания не кончились");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            };
        macro_rules! http_step {
            ($name:expr, $method:expr, $url:expr, $body:expr) => {{
                let req = Request::from_target(
                    Method::from_bytes($method.as_bytes()).unwrap(),
                    $url,
                    HeaderMap::new(),
                    Some("127.0.0.1".parse().unwrap()),
                )
                .unwrap()
                .with_body($body.as_bytes().to_vec());
                let r = server.handle(req).await;
                let mut st = empty($name);
                st.method = $method.into();
                st.url = $url.into();
                st.req_body = $body.into();
                st.status = r.status;
                st.body = mask(&String::from_utf8_lossy(&r.body));
                got.push(st);
            }};
        }
        macro_rules! tick_step {
            ($name:expr, $at:expr, $times:expr) => {{
                for _ in 0..$times {
                    sched.tick($at, &tz, &stop);
                    settle(&sched).await;
                }
                let mut st = empty($name);
                st.jobs = Some(jobs_value(&sched));
                st.requests = take_requests();
                got.push(st);
            }};
        }

        let t1: Timestamp = "2026-12-18T12:30:00Z".parse().unwrap();
        reload("load", &mut got);
        reload("unchanged", &mut got);
        http_step!("admin before", "GET", "/admin/scheduler", "");
        sched.tick(t1, &tz, &stop);
        tokio::time::timeout(Duration::from_secs(10), slow_rx.recv())
            .await
            .unwrap()
            .unwrap();
        settle(&sched).await;
        let mut st = empty("first tick");
        st.jobs = Some(jobs_value(&sched));
        st.requests = take_requests();
        got.push(st);
        tick_step!("two more ticks", t1, 2);
        tick_step!("12:31", t1 + jiff::SignedDuration::from_mins(1), 1);
        http_step!("admin counters", "GET", "/admin/scheduler", "");

        tokio::time::sleep(Duration::from_millis(20)).await;
        write_crontab(&g.crontab2);
        reload("edited", &mut got);
        http_step!("admin after edit", "GET", "/admin/scheduler", "");
        let four: Timestamp = "2026-12-18T04:00:00Z".parse().unwrap();
        tick_step!("04:00", four, 1);

        release_tx.send(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while sched.jobs().iter().any(|j| j["running"] == true) {
            assert!(Instant::now() < deadline, "/slow не отпустило флаг");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut st = empty("released");
        st.jobs = Some(jobs_value(&sched));
        st.requests = take_requests();
        got.push(st);
        tick_step!("after release", t1, 1);

        tokio::time::sleep(Duration::from_millis(20)).await;
        write_crontab(&g.crontab3);
        reload("no usable jobs", &mut got);
        std::fs::remove_file(&path).unwrap();
        reload("missing", &mut got);
        http_step!("admin missing", "GET", "/admin/scheduler", "");
        std::fs::create_dir(&path).unwrap();
        reload("directory", &mut got);
        std::fs::remove_dir(&path).unwrap();

        write_crontab(&g.crontab2);
        http_step!("disable", "POST", "/admin/config", r#"{"scheduler":false}"#);
        http_step!("admin disabled", "GET", "/admin/scheduler", "");

        let mut failures = Vec::new();
        assert_eq!(got.len(), g.steps.len());
        for (want, got) in g.steps.iter().zip(&got) {
            assert_eq!(want.name, got.name);
            if want != got {
                failures.push(format!("go:   {want:?}\nrust: {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    }

    /// `TestReloadPicksUpEditsAndKeepsJobsOnError`; флаг идущего задания
    /// переживает перечитывание.
    #[test]
    fn reload_picks_up_edits_and_keeps_jobs_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crontab");
        std::fs::write(&path, "*/5 * * * *  curl -s \"http://x/a\"\n").unwrap();
        let s = Scheduler::new(&path, "crontab", "http://x", on);
        s.reload().unwrap();
        assert_eq!(s.job_count(), 1);
        let first = s.loaded().jobs.as_ref().unwrap()[0].clone();
        first.running.store(true, Ordering::SeqCst);

        std::thread::sleep(Duration::from_millis(10));
        std::fs::write(
            &path,
            "*/5 * * * *  curl -s \"http://x/a\"\n*/10 * * * * curl -s \"http://x/b\"\n",
        )
        .unwrap();
        s.reload().unwrap();
        assert_eq!(s.job_count(), 2);
        let again = s.loaded().jobs.as_ref().unwrap()[0].clone();
        assert!(again.running.load(Ordering::SeqCst));
        assert!(
            !s.loaded().jobs.as_ref().unwrap()[1]
                .running
                .load(Ordering::SeqCst)
        );
        first.running.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while again.running.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "флаг не снялся");
            std::thread::sleep(Duration::from_millis(20));
        }

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            s.reload().unwrap_err(),
            "cannot read crontab: stat crontab: no such file or directory"
        );
        assert_eq!(s.job_count(), 2);

        std::fs::write(&path, "# nothing\n").unwrap();
        assert_eq!(s.reload().unwrap_err(), "crontab has no usable jobs");
        assert_eq!(s.job_count(), 2);
    }

    /// Файл перечитывается и тогда, когда время изменения то же, а размер — нет.
    #[test]
    fn reload_notices_a_new_size_at_the_same_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crontab");
        std::fs::write(&path, "* * * * * curl \"/a\"\n").unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let s = Scheduler::new(&path, "crontab", "http://x", on);
        s.reload().unwrap();
        std::fs::write(&path, "* * * * * curl \"/a\"\n* * * * * curl \"/b\"\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        s.reload().unwrap();
        assert_eq!(s.job_count(), 2);
    }

    /// Строка в 1 МиБ — ошибка чтения `bufio.Scanner`: задания до неё остаются.
    #[test]
    fn a_line_too_long_ends_the_file() {
        let mut data = b"* * * * * curl \"/a\"\n".to_vec();
        data.extend(std::iter::repeat_n(b'x', 1024 * 1024));
        data.extend(b"\n* * * * * curl \"/b\"\n");
        let (jobs, warnings) = parse_crontab(&data);
        assert_eq!(jobs.len(), 1);
        assert_eq!(warnings, ["read error: bufio.Scanner: token too long"]);
    }
}
