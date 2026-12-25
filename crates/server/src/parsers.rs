//! Здоровье парсеров: `/stats/parsers` (`server/trackerstatus.go`),
//! `/health/background-jobs` (`server/jobs.go`) и
//! `/cron/maintenance/parseallstatus` (`server/parseallstatus.go`) jacred-go.
//!
//! `/stats/parsers` сводит по каждому трекеру конфиг (хост, отключён ли, режим),
//! реестр Cloudflare (каким путём трекер ходит на деле), хранилище сессий (есть
//! ли вход — только имена и время, без значений кук), последние запуски и
//! идущий обход. Из этого выводится приговор `health`, его рисуют страница
//! `/trackers` и значок в боковой панели.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use ulov_cron::STATUS_WORK_LOGIN;
use ulov_cron::jobs::{self, JobStatus};
use ulov_filedb::gostr;
use ulov_filedb::gotime::{self, GoTime};

use crate::gojson::write_string;
use crate::runs::TrackerRun;
use crate::{Request, Response, Server};

/// `jobMovingWindow`: сколько обход может не закрывать страниц, чтобы его ход
/// ещё считался признаком, что трекер жив.
const JOB_MOVING_WINDOW: Duration = Duration::from_secs(10 * 60);

fn system_to_go(t: SystemTime) -> GoTime {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => GoTime::from_unix(d.as_secs() as i64, i64::from(d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            GoTime::from_unix(-(d.as_secs() as i64), -i64::from(d.subsec_nanos()))
        }
    }
}

/// `GET /health/background-jobs`: операции cron, которые идут сейчас.
pub(crate) fn background_jobs(req: &Request) -> Response {
    if req.method != axum::http::Method::GET {
        let mut r = Response::json_line(405, &json!({"error": "GET only"}));
        r.set_header("Allow", "GET");
        return r;
    }
    let rows: Vec<Value> = jobs::running_jobs()
        .into_iter()
        .map(|j| {
            let mut row = Map::new();
            row.insert("id".into(), json!(j.id));
            row.insert("tracker".into(), json!(j.tracker));
            row.insert("job".into(), json!(j.op));
            row.insert(
                "startedAtUtc".into(),
                json!(gotime::format_rfc3339_utc(system_to_go(j.started_at))),
            );
            row.insert("elapsedSeconds".into(), json!(j.elapsed.as_secs()));
            row.insert("pagesCompleted".into(), json!(j.pages_done));
            row.insert("pagesTotal".into(), json!(j.pages_total));
            row.insert("percent".into(), json!(j.percent));
            row.insert("idleSeconds".into(), json!(j.idle.as_secs()));
            row.insert("summary".into(), json!(j.summary));
            if let Some(t) = j.stalls_at {
                row.insert(
                    "stallsAtUtc".into(),
                    json!(gotime::format_rfc3339_utc(system_to_go(t))),
                );
            }
            if let Some(t) = j.deadline {
                row.insert(
                    "deadlineUtc".into(),
                    json!(gotime::format_rfc3339_utc(system_to_go(t))),
                );
            }
            if !j.cancelled.is_empty() {
                row.insert("cancelled".into(), json!(j.cancelled));
            }
            Value::Object(row)
        })
        .collect();
    Response::json_line(200, &json!({"jobs": rows}))
}

/// `trackerNames`: трекеры маршрутов `/cron`, по имени.
fn tracker_names() -> Vec<(String, &'static str)> {
    let mut out: Vec<(String, &'static str)> = ulov_config::Trackers::NAMES
        .iter()
        .map(|n| (n.to_ascii_lowercase(), *n))
        .collect();
    out.sort();
    out
}

/// Идущий обход в строке трекера (`TrackerJob`).
struct RunningJob {
    op: String,
    pages_completed: i64,
    pages_total: i64,
    percent: Option<i64>,
    elapsed_seconds: u64,
    idle_seconds: u64,
    summary: String,
}

impl RunningJob {
    fn from_status(j: JobStatus) -> RunningJob {
        RunningJob {
            op: j.op,
            pages_completed: j.pages_done,
            pages_total: j.pages_total,
            percent: j.percent,
            elapsed_seconds: j.elapsed.as_secs(),
            idle_seconds: j.idle.as_secs(),
            summary: j.summary,
        }
    }
}

/// Приговор (`TrackerHealth`).
#[derive(Debug, PartialEq)]
struct Health {
    key: &'static str,
    attention: bool,
    why: String,
}

impl Health {
    fn new(key: &'static str, attention: bool) -> Health {
        Health {
            key,
            attention,
            why: String::new(),
        }
    }
}

/// Строка `/stats/parsers` (`TrackerState`).
struct TrackerState {
    name: String,
    host: String,
    disabled: bool,
    fetch_mode: String,
    route: &'static str,
    cf_since: Option<GoTime>,
    auth: &'static str,
    auth_since: Option<GoTime>,
    runs: Vec<TrackerRun>,
    running: Option<RunningJob>,
}

fn run_at(r: &TrackerRun) -> GoTime {
    gotime::parse_rfc3339_strict(&r.at).unwrap_or(gotime::ZERO)
}

/// `trackerHealth`: самое свежее осмысленное свидетельство о трекере.
///
/// Отказ авторизации старше `authSince` уже опровергнут: трекер с тех пор
/// вошёл. Это не «работает» (после входа запуска не было), а своё состояние,
/// которое человека не зовёт.
fn tracker_health(st: &TrackerState, local: &jiff::tz::TimeZone) -> Health {
    if st.disabled {
        return Health::new("disabled", false);
    }
    let Some(run) = st.runs.first() else {
        return Health::new("unknown", false);
    };
    let auth_failed = run.status == STATUS_WORK_LOGIN;
    // Обход, который идёт и уже закрыл страницу, главнее любого записанного
    // приговора. Без закрытых страниц он ни о чём не говорит: после перезапуска
    // весь crontab стартует разом, и у всех «idle 0».
    if let Some(j) = &st.running
        && j.pages_completed > 0
        && Duration::from_secs(j.idle_seconds) < JOB_MOVING_WINDOW
    {
        return Health {
            key: "running",
            attention: false,
            why: j.summary.clone(),
        };
    }
    if auth_failed
        && let Some(since) = st.auth_since
        && since > run_at(run)
    {
        if st.runs.iter().any(|r| run_at(r) > since && r.ok()) {
            return Health::new("ok", false);
        }
        let secs = since.unix_nanos().div_euclid(1_000_000_000) as i64;
        let t = jiff::Timestamp::from_second(secs)
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
            .to_zoned_datetime(local.clone());
        return Health {
            key: "authed-since",
            attention: false,
            why: format!(
                "вход выполнен после последнего прогона ({})",
                t.strftime("%H:%M:%S")
            ),
        };
    }
    if auth_failed {
        Health::new("auth", true)
    } else if run.status == "cf-challenge" {
        Health::new("cf", true)
    } else if run.http >= 400 || !run.error.is_empty() || run.status == "error" {
        Health::new("error", true)
    } else if run.failed > 0 {
        Health::new("partial", true)
    } else {
        Health::new("ok", false)
    }
}

/// `firstNonEmptyStr`: первое непустое после обрезки пробелов.
fn first_non_empty(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .unwrap_or("")
        .to_string()
}

/// `GET /stats/parsers`.
pub(crate) fn stats_parsers(s: &Server, req: &Request) -> Response {
    if req.method != axum::http::Method::GET {
        return Response::new(405);
    }
    let cfg = s.config();
    let cf = s.cf_auto().map(|c| c.snapshot()).unwrap_or_default();
    let store = s.sessions();
    let disabled: Vec<String> = cfg
        .disable_trackers
        .iter()
        .map(|d| gostr::to_lower(d.trim()))
        .collect();
    // Снимок на весь ответ; записи, которые сторож уже осудил, не в счёт.
    let mut running: std::collections::HashMap<String, RunningJob> = Default::default();
    for j in jobs::running_jobs() {
        if j.cancelled.is_empty() {
            running.insert(j.tracker.clone(), RunningJob::from_status(j));
        }
    }
    let local = jiff::tz::TimeZone::system();
    let names = tracker_names();
    let mut out = String::new();
    out.push_str(&format!("{{\"count\":{},\"trackers\":[", names.len()));
    for (i, (name, section)) in names.into_iter().enumerate() {
        let ts = cfg.trackers.get(section).cloned().unwrap_or_default();
        let mut st = TrackerState {
            host: first_non_empty(&[&ts.alias, &ts.host]),
            disabled: disabled.contains(&name),
            fetch_mode: ts.fetch_mode.clone(),
            route: "standard",
            cf_since: None,
            auth: "none",
            auth_since: None,
            runs: s.runs.for_tracker(&name),
            running: None,
            name,
        };
        // Путь решает автоопределение Cloudflare, а не fetchmode: конфиг тут
        // только подсказка.
        let domain = ulov_fetch::domain_from_host(&st.host);
        if let Some(t) = cf.get(&domain) {
            st.route = "flare";
            st.cf_since = Some(system_to_go(*t));
        } else if ts.fetch_mode.eq_ignore_ascii_case("flaresolverr") {
            st.route = "flare";
        }
        if !ts.cookie.trim().is_empty() {
            st.auth = "cookie";
        } else if !ts.login.u.trim().is_empty() && !ts.login.p.trim().is_empty() {
            st.auth = "login";
        }
        if st.auth != "none" && !domain.is_empty() {
            // Только имена и время: значение куки — готовая учётная запись.
            let (cookie, at) = store.load_auth(&domain);
            if !cookie.trim().is_empty() {
                st.auth = "session";
                st.auth_since = at.map(|t| {
                    let secs = t
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    GoTime::from_unix(secs, 0)
                });
            }
        }
        st.running = running.remove(&st.name);
        let health = tracker_health(&st, &local);
        if i > 0 {
            out.push(',');
        }
        write_state(&mut out, &st, &health);
    }
    out.push_str("]}\n");
    Response::json_bytes(200, out.into_bytes())
}

/// `json.Marshal(TrackerState)`: поля в порядке структуры, `omitempty`.
fn write_state(out: &mut String, st: &TrackerState, h: &Health) {
    let key = |out: &mut String, k: &str| {
        out.push_str(",\"");
        out.push_str(k);
        out.push_str("\":");
    };
    out.push_str("{\"name\":");
    write_string(out, &st.name);
    key(out, "host");
    write_string(out, &st.host);
    key(out, "disabled");
    out.push_str(if st.disabled { "true" } else { "false" });
    if !st.fetch_mode.is_empty() {
        key(out, "fetchmode");
        write_string(out, &st.fetch_mode);
    }
    key(out, "route");
    write_string(out, st.route);
    if let Some(t) = st.cf_since {
        key(out, "cfSince");
        write_string(out, &gotime::format_rfc3339_nano(t));
    }
    key(out, "auth");
    write_string(out, st.auth);
    if let Some(t) = st.auth_since {
        key(out, "authSince");
        write_string(out, &gotime::format_rfc3339_nano(t));
    }
    key(out, "runs");
    out.push('[');
    for (i, r) in st.runs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        r.write_json(out);
    }
    out.push(']');
    if let Some(j) = &st.running {
        key(out, "running");
        out.push_str("{\"job\":");
        write_string(out, &j.op);
        out.push_str(&format!(
            ",\"pagesCompleted\":{},\"pagesTotal\":{}",
            j.pages_completed, j.pages_total
        ));
        if let Some(p) = j.percent {
            out.push_str(&format!(",\"percent\":{p}"));
        }
        out.push_str(&format!(
            ",\"elapsedSeconds\":{},\"idleSeconds\":{},\"summary\":",
            j.elapsed_seconds, j.idle_seconds
        ));
        write_string(out, &j.summary);
        out.push('}');
    }
    key(out, "health");
    out.push_str("{\"key\":");
    write_string(out, h.key);
    out.push_str(if h.attention {
        ",\"attention\":true"
    } else {
        ",\"attention\":false"
    });
    if !h.why.is_empty() {
        out.push_str(",\"why\":");
        write_string(out, &h.why);
    }
    out.push_str("}}");
}

/// `GET /cron/maintenance/parseallstatus[?tracker=]`: сколько каждому обходу
/// осталось, по файлам на диске (переживает перезапуск, в отличие от
/// `/health/background-jobs`).
///
/// Страницы считаются по файлу задач, а не через парсеры: у каждого своя форма
/// карты, но в каждой странице есть ключ `page`, а пройденная в этом цикле
/// несёт `parseAllCycleId`. Число сверяется с `mapCount` файла цикла.
pub(crate) fn parse_all_status(s: &Server, req: &Request) -> Response {
    if req.method != axum::http::Method::GET {
        let mut r = Response::json_line(405, &json!({"ok": false, "error": "GET only"}));
        r.set_header("Allow", "GET");
        return r;
    }
    let dir = s.db.data_dir().join("temp");
    let mut paths: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with("_parseAllCycle.json"))
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    let only = gostr::to_lower(req.query().get("tracker").trim());
    let mut rows = Vec::new();
    for name in paths {
        let tracker = jobs::tracker_from_cycle_path(&name);
        if tracker.is_empty() || (!only.is_empty() && tracker != only) {
            continue;
        }
        let Some(cycle) = ulov_cron::cycle::load_cycle(&dir.join(&name)) else {
            // Нет годного файла цикла — все страницы не пройдены: худшее, что
            // из этого выйдет, — лишний обход, а не пропущенный хвост.
            rows.push(status_row(
                &tracker,
                None,
                (0, 0),
                "no readable cycle checkpoint — every page counts as pending",
            ));
            continue;
        };
        let task_path = dir.join(format!("{tracker}_taskParse.json"));
        match count_cycle_pages(&task_path, &cycle.cycle_id) {
            Err(e) => rows.push(status_row(
                &tracker,
                Some(&cycle),
                (0, 0),
                &format!("task map unreadable: {e}"),
            )),
            Ok((pages, done)) => {
                let note = if cycle.map_count > 0 && pages != cycle.map_count as i64 {
                    "the map holds a different number of pages than the checkpoint recorded"
                } else {
                    ""
                };
                rows.push(status_row(&tracker, Some(&cycle), (pages, done), note));
            }
        }
    }
    let mut out = String::from("{\"ok\":true,\"trackers\":[");
    out.push_str(&rows.join(","));
    out.push_str("]}\n");
    Response::json_bytes(200, out.into_bytes())
}

/// `json.Marshal(parseAllTrackerStatus)`.
fn status_row(
    tracker: &str,
    cycle: Option<&ulov_cron::cycle::Cycle>,
    (pages, done): (i64, i64),
    note: &str,
) -> String {
    let mut out = String::from("{\"tracker\":");
    write_string(&mut out, tracker);
    out.push_str(",\"cycleId\":");
    write_string(&mut out, cycle.map_or("", |c| &c.cycle_id));
    if let Some(c) = cycle
        && !c.started_at.is_empty()
    {
        out.push_str(",\"startedAt\":");
        write_string(&mut out, &c.started_at);
    }
    let percent = if pages > 0 { done * 100 / pages } else { 0 };
    out.push_str(&format!(
        ",\"mapCount\":{},\"pages\":{pages},\"done\":{done},\"pending\":{},\"percent\":{percent}",
        cycle.map_or(0, |c| c.map_count),
        pages - done
    ));
    if !note.is_empty() {
        out.push_str(",\"note\":");
        write_string(&mut out, note);
    }
    out.push('}');
    out
}

/// `countCyclePages`: сколько в карте задач страниц и сколько из них пройдено в
/// цикле `cycle_id`. Ошибка — текст как у Go (`open …: no such file or
/// directory`); у негодного JSON — от serde.
fn count_cycle_pages(path: &Path, cycle_id: &str) -> Result<(i64, i64), String> {
    let b = std::fs::read(path).map_err(|e| {
        let op = if path.is_dir() { "read" } else { "open" };
        format!(
            "{op} {}: {}",
            path.display(),
            ulov_filedb::go_errno_text(&e)
        )
    })?;
    let doc: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
    let (mut pages, mut done) = (0, 0);
    walk_task_pages(&doc, &mut |page| {
        pages += 1;
        if let Some(Value::String(id)) = page.get("parseAllCycleId")
            && !id.is_empty()
            && id == cycle_id
        {
            done += 1;
        }
    });
    Ok((pages, done))
}

/// `walkTaskPages`: каждый объект с ключом `page`, какой бы ни была карта вокруг.
fn walk_task_pages(node: &Value, visit: &mut impl FnMut(&Map<String, Value>)) {
    match node {
        Value::Object(m) => {
            if m.contains_key("page") {
                visit(m);
                return;
            }
            for v in m.values() {
                walk_task_pages(v, visit);
            }
        }
        Value::Array(a) => {
            for v in a {
                walk_task_pages(v, visit);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(at: &str, status: &str) -> TrackerRun {
        TrackerRun {
            tracker: "x".into(),
            op: "parse".into(),
            at: at.into(),
            http: 200,
            status: status.into(),
            ..Default::default()
        }
    }

    fn state(runs: Vec<TrackerRun>) -> TrackerState {
        TrackerState {
            name: "x".into(),
            host: String::new(),
            disabled: false,
            fetch_mode: String::new(),
            route: "standard",
            cf_since: None,
            auth: "none",
            auth_since: None,
            runs,
            running: None,
        }
    }

    #[test]
    fn health_like_go() {
        let utc = jiff::tz::TimeZone::UTC;
        let h = |st: &TrackerState| tracker_health(st, &utc);
        assert_eq!(h(&state(vec![])).key, "unknown");
        let mut st = state(vec![run("2026-12-20T10:00:00Z", "work_login")]);
        assert_eq!(h(&st), Health::new("auth", true));
        st.auth_since = gotime::parse_rfc3339_strict("2026-12-20T10:00:05Z");
        assert_eq!(
            h(&st).why,
            "вход выполнен после последнего прогона (10:00:05)"
        );
        // Позже входа — запуск другой операции: годится только удачный
        // (`Ok`). У Go запуски трекера отсортированы от новых, и до этой
        // проверки дело не доходит; здесь порядок другой нарочно.
        st.runs.push(run("2026-12-20T11:00:00Z", "error"));
        assert_eq!(h(&st).key, "authed-since");
        st.runs[1].status = "ok".into();
        st.runs[1].http = 404;
        assert_eq!(h(&st).key, "authed-since");
        st.runs[1].http = 200;
        assert_eq!(h(&st).key, "ok");
        st.disabled = true;
        assert_eq!(h(&st).key, "disabled");
        let mut st = state(vec![run("2026-12-20T10:00:00Z", "ok")]);
        st.runs[0].http = 404;
        assert_eq!(h(&st).key, "error");
        st.runs[0].http = 399;
        assert_eq!(h(&st).key, "ok");
        st.runs[0].failed = 1;
        assert_eq!(h(&st), Health::new("partial", true));
        st.running = Some(RunningJob {
            op: "parsealltask".into(),
            pages_completed: 0,
            pages_total: 5,
            percent: Some(0),
            elapsed_seconds: 8,
            idle_seconds: 0,
            summary: "s".into(),
        });
        // Ни одной закрытой страницы — не свидетельство.
        assert_eq!(h(&st).key, "partial");
        st.running.as_mut().unwrap().pages_completed = 1;
        assert_eq!(h(&st).key, "running");
        st.running.as_mut().unwrap().idle_seconds = 600;
        assert_eq!(h(&st).key, "partial");
    }

    #[test]
    fn walks_every_shape_of_task_map() {
        let doc = json!({
            "12": [{"page": 0, "parseAllCycleId": "c"}, {"page": 1}],
            "list": [{"page": 2, "parseAllCycleId": "d"}],
            "nested": {"a": {"b": [{"page": 3, "parseAllCycleId": "c", "x": {"page": 9}}]}}
        });
        let (mut pages, mut done) = (0, 0);
        walk_task_pages(&doc, &mut |p| {
            pages += 1;
            if p.get("parseAllCycleId") == Some(&json!("c")) {
                done += 1;
            }
        });
        assert_eq!((pages, done), (4, 2));
    }
}
