//! `/health/background-jobs`, `/stats/parsers` и `/cron/maintenance/parseallstatus`
//! против эталона Go (`tests/golden/jobs.json`, генератор — `tools/server-golden`,
//! `jobsgen`). Тест повторяет сценарий генератора: те же файлы, те же
//! синтетические операции в том же порядке, тот же `parsealltask` rutor на
//! сайте, который не отвечает, со сторожем в 2 с.
//!
//! Маски — те же, что у генератора (`jobsMask`).

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, Method};
use regex::Regex;
use serde::Deserialize;
use ulov_cron::Cron;
use ulov_cron::jobs::{self, JobLimits};
use ulov_fetch::flare::{BoxFuture, V1Request, V1Response};
use ulov_fetch::{Fetcher, FlareBackend};
use ulov_filedb::Db;
use ulov_filedb::gotime::{self, GoTime};
use ulov_filedb::tracks::TracksDb;
use ulov_server::{Request, Response, Server, VersionInfo};

struct NoFlare;

impl FlareBackend for NoFlare {
    fn request(&self, _req: V1Request, _timeout: Duration) -> BoxFuture<'_, V1Response> {
        Box::pin(async { V1Response::error("no browser in tests") })
    }
    fn recycle<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Deserialize)]
struct Golden {
    config: String,
    files: std::collections::BTreeMap<String, String>,
    dirs: Vec<String>,
    steps: Vec<Step>,
    #[serde(rename = "runsFile")]
    runs_file: String,
}

#[derive(Deserialize, Clone)]
struct Step {
    name: String,
    method: String,
    url: String,
    status: u16,
    #[serde(default)]
    allow: String,
    body: String,
}

/// `jobsAuthAnimelayer`: 2026-12-20T10:30:00Z.
const AUTH_ANIMELAYER: i64 = 1_797_762_600;

struct Masks {
    start: SystemTime,
    cf_recent: i64,
    data: String,
    fake: String,
}

impl Masks {
    fn apply(&self, body: &str) -> String {
        let mut body = body.replace(&self.fake, "FAKE");
        body = Regex::new(r#""(startedAtUtc|stallsAtUtc|deadlineUtc)":"[^"]*""#)
            .unwrap()
            .replace_all(&body, r#""$1":"T""#)
            .into_owned();
        body = Regex::new(r#""(elapsedSeconds|idleSeconds)":\d+"#)
            .unwrap()
            .replace_all(&body, r#""$1":0"#)
            .into_owned();
        body = Regex::new(r"elapsed [0-9hms.]+")
            .unwrap()
            .replace_all(&body, "elapsed N")
            .into_owned();
        let start = GoTime::from_unix(
            self.start.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64,
            i64::from(
                self.start
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .subsec_nanos(),
            ),
        );
        body = Regex::new(r#""at":"([^"]*)","seconds":[^,]+"#)
            .unwrap()
            .replace_all(
                &body,
                |c: &regex::Captures| match gotime::parse_rfc3339_strict(&c[1]) {
                    Some(t) if t >= start => r#""at":"NOW","seconds":0"#.to_string(),
                    _ => c[0].to_string(),
                },
            )
            .into_owned();
        body = body.replace(
            &gotime::format_rfc3339_nano(GoTime::from_unix(self.cf_recent, 0)),
            "CFRECENT",
        );
        let local = jiff::Timestamp::from_second(AUTH_ANIMELAYER)
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime("%H:%M:%S")
            .to_string();
        body = body.replace(&format!("прогона ({local})"), "прогона (AUTHLOCAL)");
        body = body.replace(&self.data, "DATA");
        Regex::new(r"task map unreadable: ([^\x22]*)")
            .unwrap()
            .replace_all(&body, |c: &regex::Captures| {
                if c[1].starts_with("open ") || c[1].starts_with("read ") {
                    c[0].to_string()
                } else {
                    "task map unreadable: JSONERR".to_string()
                }
            })
            .into_owned()
    }
}

fn req(method: &str, target: &str) -> Request {
    let local: IpAddr = "127.0.0.1".parse().unwrap();
    Request::from_target(
        Method::from_bytes(method.as_bytes()).unwrap(),
        &format!("http://127.0.0.1{target}"),
        HeaderMap::new(),
        Some(local),
    )
    .unwrap()
}

fn allow(r: &Response) -> String {
    r.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("allow"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// Поддельный rutor: страница не отвечает, пока её не отпустят.
async fn serve_fake(
    hit: tokio::sync::mpsc::UnboundedSender<()>,
    release: tokio::sync::watch::Receiver<bool>,
) -> String {
    let app = axum::Router::new().fallback(move || {
        let hit = hit.clone();
        let mut release = release.clone();
        async move {
            let _ = hit.send(());
            let _ = release.wait_for(|r| *r).await;
            ""
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn write_files(g: &Golden, data: &Path, cf_recent: i64, cf_expired: i64) {
    for (name, content) in &g.files {
        let p = data.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let content = content
            .replace("CFRECENT", &cf_recent.to_string())
            .replace("CFEXPIRED", &cf_expired.to_string());
        std::fs::write(p, content).unwrap();
    }
    for d in &g.dirs {
        std::fs::create_dir_all(data.join(d)).unwrap();
    }
    std::fs::create_dir_all(data.join("fdb")).unwrap();
}

/// Ответ Go без строк, которых здесь нет в `/stats/parsers`: viruseproject не
/// перенесён, а `bitruapi` — прежний адрес bitru, того же парсера.
fn without_go_rows(step: &Step) -> Step {
    let mut step = step.clone();
    if step.url != "/stats/parsers" || step.status != 200 {
        return step;
    }
    for name in ["bitruapi", "viruseproject"] {
        let start = step.body.find(&format!(r#"{{"name":"{name}""#)).unwrap();
        let mut depth = 0;
        let len = step.body[start..]
            .find(|c| {
                depth += i32::from(c == '{') - i32::from(c == '}');
                depth == 0
            })
            .unwrap();
        let end = start + len + 1;
        // Вместе с запятой перед строкой: первой она не бывает.
        step.body.replace_range(start - 1..end, "");
    }
    step.body = step.body.replace(r#""count":25"#, r#""count":23"#);
    step
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_jobs_and_parser_health_like_go() {
    let g: Golden = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/jobs.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("Data");
    let start = SystemTime::now();
    let now_secs = start.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let (cf_recent, cf_expired) = (now_secs - 3600, now_secs - 31 * 24 * 3600);
    write_files(&g, &data, cf_recent, cf_expired);

    let (hit_tx, mut hit_rx) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let fake = serve_fake(hit_tx, release_rx).await;
    let (cfg, warnings) = ulov_config::parse(&g.config.replace("FAKE", &fake));
    assert!(warnings.is_empty(), "{warnings:?}");
    let db = Arc::new(Db::new(cfg.clone(), &data));
    db.rebuild_indexes().unwrap();
    let fetcher = Fetcher::new(cfg.clone(), &data, Arc::new(NoFlare));
    let server = Server::new(
        cfg.clone(),
        db.clone(),
        Arc::new(TracksDb::new(&data)),
        VersionInfo {
            version: "t".into(),
            git_sha: "t".into(),
            git_branch: "t".into(),
            build_date: "t".into(),
        },
    );
    server.set_cf_auto(fetcher.cf_auto().clone());
    server.set_sessions(fetcher.sessions().clone());
    server.set_cron(Cron::new(cfg, db, fetcher, &data));
    server.set_job_limits(|op| {
        if op == "parsealltask" {
            JobLimits {
                stall: Duration::from_secs(2),
                wall: Duration::ZERO,
            }
        } else {
            JobLimits::default()
        }
    });

    let masks = Masks {
        start,
        cf_recent,
        data: data.to_string_lossy().into_owned(),
        fake: fake.clone(),
    };
    let steps: Vec<Step> = g.steps.iter().map(without_go_rows).collect();
    let mut expected = steps.iter();
    let mut failures = Vec::new();
    let mut check = |step: &Step, r: &Response| {
        let body = masks.apply(&String::from_utf8_lossy(&r.body));
        if r.status != step.status || allow(r) != step.allow || body != step.body {
            failures.push(format!(
                "{} {} {}\n  go:   {} allow={:?} {}\n  rust: {} allow={:?} {}",
                step.name,
                step.method,
                step.url,
                step.status,
                step.allow,
                step.body,
                r.status,
                allow(r),
                body
            ));
        }
    };
    macro_rules! step {
        ($name:expr) => {{
            let st = expected.next().expect("эталон кончился").clone();
            assert_eq!(st.name, $name);
            let r = server.handle(req(&st.method, &st.url)).await;
            check(&st, &r);
        }};
    }

    step!("no jobs");
    // Синтетические операции — как в генераторе, по порядку запуска.
    let pause = || std::thread::sleep(Duration::from_millis(2));
    let hour = Duration::from_secs(3600);
    let stall = |d| JobLimits {
        stall: d,
        wall: Duration::ZERO,
    };
    let wall = |d| JobLimits {
        stall: Duration::ZERO,
        wall: d,
    };
    let mut syn = vec![jobs::start_job("anibelka", "parsealltask", stall(hour))];
    jobs::note_sweep_total("anibelka", 7);
    for settled in [true, false, true, true] {
        jobs::note_sweep_attempt("anibelka", settled);
    }
    pause();
    syn.push(jobs::start_job(" Kinozal ", "UpdateTasksParse", wall(hour)));
    pause();
    syn.push(jobs::start_job("toloka", "parse", JobLimits::default()));
    pause();
    syn.push(jobs::start_job("torrentby", "parselatest", stall(hour)));
    jobs::note_sweep_attempt("torrentby", true);
    jobs::note_sweep_attempt("torrentby", true);
    pause();
    syn.push(jobs::start_job("rutracker", "parsealltask", stall(hour)));
    jobs::note_sweep_total("rutracker", 3);
    pause();
    syn.push(jobs::start_job("nosuch", "parse", JobLimits::default()));
    pause();
    syn.push(jobs::start_job(
        "korsars",
        "parsealltask",
        JobLimits::default(),
    ));
    jobs::note_sweep_total("korsars", 1);
    jobs::note_sweep_attempt("korsars", true);
    jobs::note_sweep_attempt("korsars", true);
    pause();
    let selezen = jobs::start_job("selezen", "parsealltask", wall(Duration::from_millis(20)));
    let (tx, rx) = tokio::sync::oneshot::channel();
    selezen.set_cancel(move || {
        let _ = tx.send(());
    });
    syn.push(selezen);
    jobs::note_sweep_total("selezen", 4);
    jobs::note_sweep_attempt("selezen", true);
    rx.await.unwrap();

    step!("synthetic jobs");
    step!("jobs post");
    step!("parsers");
    step!("parsers post");
    step!("parseallstatus");
    step!("parseallstatus one");
    step!("parseallstatus none");
    step!("parseallstatus post");
    for j in &syn {
        j.finish();
    }
    step!("finished");

    // Сторож: parsealltask rutor висит на первой странице.
    let first = {
        let server = server.clone();
        tokio::spawn(async move { server.handle(req("GET", "/cron/rutor/parsealltask")).await })
    };
    tokio::time::timeout(Duration::from_secs(20), hit_rx.recv())
        .await
        .expect("rutor не запросил страницу")
        .unwrap();
    step!("sweep running");
    step!("second sweep");
    let r = tokio::time::timeout(Duration::from_secs(20), first)
        .await
        .expect("сторож не сработал")
        .unwrap();
    let _ = release_tx.send(true);
    let st = expected.next().unwrap().clone();
    assert_eq!(st.name, "watchdog");
    check(&st, &r);
    step!("after watchdog");
    step!("parsers after");
    assert!(expected.next().is_none(), "в эталоне остались шаги");

    let runs = std::fs::read_to_string(data.join("temp/tracker_runs.json")).unwrap();
    let runs = masks.apply(&runs);
    if runs != g.runs_file {
        failures.push(format!(
            "tracker_runs.json\n  go:   {}\n  rust: {runs}",
            g.runs_file
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
