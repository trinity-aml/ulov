//! Идущие операции cron и сторожевой таймер — порт `core/jobs.go` jacred-go.
//!
//! Сколько прошёл обход, узнаётся не от парсеров, а из двух общих функций
//! цикла ([`crate::cycle`]): начало цикла сообщает, сколько страниц осталось
//! (`note_sweep_total`), каждая попытка страницы — что обход жив, а закрытая
//! страница — что он продвинулся (`note_sweep_attempt`). Их зовут все двенадцать
//! парсеров с `parsealltask`.
//!
//! Сторожевой таймер (`JobLimitsForOp`):
//! - `parsealltask`, `parselatest` — отмена после 45 минут без попытки страницы;
//! - `updatetasksparse` — отмена через 30 минут после начала;
//! - `parse` и прочие — без ограничений, только видны в списке.
//!
//! У `parselatest` попыток цикла нет (они только у `parsealltask`), поэтому его
//! 45 минут считаются от начала. Так и в Go.
//!
//! Отличие от Go: отмена — это `abort` задачи обхода, и обход останавливается на
//! ближайшем `await`. В Go отменяется `context`: парсер замечает это там, где
//! его проверяет, а до того каждый запрос страницы падает сразу и тратит её
//! бюджет неудач.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ulov_fetch::go_duration;
use ulov_filedb::gostr;

/// `JobStallTimeout`: сколько обход может не пробовать ни одной страницы.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(45 * 60);
/// `JobUpdateTasksWallClock`: предел `updatetasksparse`.
pub const UPDATE_TASKS_WALL_CLOCK: Duration = Duration::from_secs(30 * 60);
/// `jobWatchInterval`: как часто проверяет сторож (не реже четверти предела).
const WATCH_INTERVAL: Duration = Duration::from_secs(60);

/// Операции, которые идут по циклу и чей ход видят функции цикла.
const SWEEP_OPS: [&str; 2] = ["parsealltask", "parselatest"];

/// Правила сторожа для операции; нулевое поле — без этого предела.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobLimits {
    /// Отмена, если столько времени не было попытки страницы.
    pub stall: Duration,
    /// Отмена через столько времени после начала.
    pub wall: Duration,
}

/// `JobLimitsForOp`.
pub fn limits_for_op(op: &str) -> JobLimits {
    match gostr::to_lower(op.trim()).as_str() {
        "parsealltask" | "parselatest" => JobLimits {
            stall: STALL_TIMEOUT,
            wall: Duration::ZERO,
        },
        "updatetasksparse" => JobLimits {
            stall: Duration::ZERO,
            wall: UPDATE_TASKS_WALL_CLOCK,
        },
        _ => JobLimits::default(),
    }
}

type CancelFn = Box<dyn FnOnce() + Send>;

/// Одна идущая операция (`Job`).
pub struct Job {
    tracker: String,
    op: String,
    started_at: SystemTime,
    started: Instant,
    limits: JobLimits,
    /// `false` у второго запуска той же операции, пока идёт первый: он не
    /// заменяет живую запись и не заводит второго сторожа.
    registered: bool,
    stop: tokio::sync::Notify,
    state: Mutex<State>,
}

struct State {
    pages_done: i64,
    pages_total: i64,
    last_activity_at: SystemTime,
    last_activity: Instant,
    cancelled: &'static str,
    cancel: Option<CancelFn>,
    finished: bool,
}

static JOBS: LazyLock<Mutex<HashMap<String, Arc<Job>>>> = LazyLock::new(Default::default);

fn jobs() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Job>>> {
    JOBS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn norm(s: &str) -> String {
    gostr::to_lower(s.trim())
}

fn job_key(tracker: &str, op: &str) -> String {
    format!("{}:{}", norm(tracker), norm(op))
}

/// `StartJob`: запомнить идущую операцию и завести сторожа. Отменять её —
/// [`Job::set_cancel`]; по окончании — [`Job::finish`].
///
/// Второй запуск той же операции того же трекера, пока идёт первый, получает
/// незарегистрированную запись: парсер ему и так ответит `work`.
pub fn start_job(tracker: &str, op: &str, limits: JobLimits) -> Arc<Job> {
    let (now_at, now) = (SystemTime::now(), Instant::now());
    let make = |registered| {
        Arc::new(Job {
            tracker: norm(tracker),
            op: norm(op),
            started_at: now_at,
            started: now,
            limits,
            registered,
            stop: tokio::sync::Notify::new(),
            state: Mutex::new(State {
                pages_done: 0,
                pages_total: 0,
                last_activity_at: now_at,
                last_activity: now,
                cancelled: "",
                cancel: None,
                finished: false,
            }),
        })
    };
    let key = job_key(tracker, op);
    let job = {
        let mut all = jobs();
        if all.contains_key(&key) {
            return make(false);
        }
        let job = make(true);
        all.insert(key, job.clone());
        job
    };
    if (!limits.stall.is_zero() || !limits.wall.is_zero())
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        rt.spawn(watch(job.clone()));
    }
    job
}

/// Сторож: раз в минуту (или в четверть самого короткого предела) смотрит,
/// не нарушен ли предел.
async fn watch(job: Arc<Job>) {
    let mut tick = WATCH_INTERVAL;
    for limit in [job.limits.stall, job.limits.wall] {
        if !limit.is_zero() && limit / 4 < tick {
            tick = limit / 4;
        }
    }
    if tick.is_zero() {
        tick = Duration::from_millis(1);
    }
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
    loop {
        tokio::select! {
            _ = job.stop.notified() => return,
            _ = timer.tick() => {
                let reason = job.overdue(Instant::now());
                if !reason.is_empty() {
                    job.cancel_now(reason);
                    return;
                }
            }
        }
    }
}

impl Job {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Чем отменить операцию. Если сторож уже успел её осудить — сразу.
    pub fn set_cancel(&self, cancel: impl FnOnce() + Send + 'static) {
        let mut st = self.state();
        if !st.cancelled.is_empty() {
            drop(st);
            cancel();
            return;
        }
        if !st.finished {
            st.cancel = Some(Box::new(cancel));
        }
    }

    /// `Finish`: убрать запись и остановить сторожа.
    pub fn finish(self: &Arc<Self>) {
        {
            let mut st = self.state();
            st.finished = true;
            st.cancel = None;
        }
        self.stop.notify_one();
        if !self.registered {
            return;
        }
        let key = job_key(&self.tracker, &self.op);
        let mut all = jobs();
        if all.get(&key).is_some_and(|j| Arc::ptr_eq(j, self)) {
            all.remove(&key);
        }
    }

    /// `CancelReason`: приговор сторожа, пусто — операция здорова.
    pub fn cancel_reason(&self) -> &'static str {
        self.state().cancelled
    }

    /// `overdue`: какой предел нарушен к моменту `now`, или пусто.
    pub fn overdue(&self, now: Instant) -> &'static str {
        let st = self.state();
        if !st.cancelled.is_empty() {
            return "";
        }
        if !self.limits.wall.is_zero()
            && now.saturating_duration_since(self.started) > self.limits.wall
        {
            return "wall-clock limit";
        }
        if !self.limits.stall.is_zero()
            && now.saturating_duration_since(st.last_activity) > self.limits.stall
        {
            return "no progress";
        }
        ""
    }

    fn cancel_now(&self, reason: &'static str) {
        let (done, total, idle, cancel) = {
            let mut st = self.state();
            if !st.cancelled.is_empty() {
                return;
            }
            st.cancelled = reason;
            (
                st.pages_done,
                st.pages_total,
                st.last_activity.elapsed(),
                st.cancel.take(),
            )
        };
        tracing::warn!(
            "{}: {} cancelled by the watchdog — {reason} ({done}/{total} pages, running {}, idle {})",
            self.tracker,
            self.op,
            go_duration(self.started.elapsed()),
            go_duration(idle),
        );
        if let Some(cancel) = cancel {
            cancel();
        }
    }

    fn status(&self, now: Instant) -> JobStatus {
        let st = self.state();
        // Отрезки — по монотонным часам, отметки — по часам стены, как у Go.
        let elapsed = now.saturating_duration_since(self.started);
        let idle = now.saturating_duration_since(st.last_activity);
        let mut out = JobStatus {
            id: format!("{}:{}", self.tracker, self.op),
            tracker: self.tracker.clone(),
            op: self.op.clone(),
            started_at: self.started_at,
            elapsed,
            pages_done: st.pages_done,
            pages_total: st.pages_total,
            percent: None,
            last_activity: st.last_activity_at,
            idle,
            stalls_at: None,
            deadline: None,
            cancelled: st.cancelled,
            summary: String::new(),
        };
        if st.pages_total > 0 {
            out.percent = Some((st.pages_done * 100 / st.pages_total).min(100));
        }
        if !self.limits.stall.is_zero() {
            out.stalls_at = Some(st.last_activity_at + self.limits.stall);
        }
        if !self.limits.wall.is_zero() {
            out.deadline = Some(self.started_at + self.limits.wall);
        }
        out.summary = summary(&out);
        out
    }
}

/// `sweepJob`: идущий обход трекера.
fn sweep_job(tracker: &str) -> Option<Arc<Job>> {
    let all = jobs();
    SWEEP_OPS
        .iter()
        .find_map(|op| all.get(&job_key(tracker, op)).cloned())
}

/// `noteSweepTotal`: сколько страниц должен этот обход.
pub fn note_sweep_total(tracker: &str, pending: i64) {
    let Some(job) = sweep_job(tracker) else {
        return;
    };
    if pending < 0 {
        return;
    }
    let mut st = job.state();
    st.pages_total = pending;
    st.last_activity_at = SystemTime::now();
    st.last_activity = Instant::now();
}

/// `noteSweepAttempt`: обход что-то делает; `settled` — страница закрыта.
///
/// Активность и ход разделены нарочно: неудачная страница не продвинула обход,
/// но он жив, и отменять череду неудач — значит убить тот самый проход, ради
/// которого есть бюджет неудач.
pub fn note_sweep_attempt(tracker: &str, settled: bool) {
    let Some(job) = sweep_job(tracker) else {
        return;
    };
    let mut st = job.state();
    st.last_activity_at = SystemTime::now();
    st.last_activity = Instant::now();
    if settled {
        st.pages_done += 1;
    }
}

/// Строка `/health/background-jobs` (`JobStatus`).
#[derive(Debug, Clone)]
pub struct JobStatus {
    pub id: String,
    pub tracker: String,
    pub op: String,
    pub started_at: SystemTime,
    pub elapsed: Duration,
    pub pages_done: i64,
    pub pages_total: i64,
    pub percent: Option<i64>,
    pub last_activity: SystemTime,
    pub idle: Duration,
    pub stalls_at: Option<SystemTime>,
    pub deadline: Option<SystemTime>,
    pub cancelled: &'static str,
    pub summary: String,
}

/// `RunningJobs`: все записи, старые первыми (равные — по id).
pub fn running_jobs() -> Vec<JobStatus> {
    let live: Vec<Arc<Job>> = jobs().values().cloned().collect();
    let now = Instant::now();
    let mut out: Vec<JobStatus> = live.iter().map(|j| j.status(now)).collect();
    out.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

fn summary(st: &JobStatus) -> String {
    let mut b = String::new();
    if st.pages_total > 0 {
        b.push_str(&format!("{}/{} pages", st.pages_done, st.pages_total));
        if let Some(p) = st.percent {
            b.push_str(&format!(" · {p}%"));
        }
    } else if st.pages_done > 0 {
        b.push_str(&format!("{} pages", st.pages_done));
    } else {
        b.push_str("running");
    }
    b.push_str(" · elapsed ");
    b.push_str(&go_duration(st.elapsed));
    if !st.cancelled.is_empty() {
        b.push_str(" · cancelled: ");
        b.push_str(st.cancelled);
    }
    b
}

/// `TrackerFromCyclePath`: обратная к [`crate::cycle::cycle_path`].
pub fn tracker_from_cycle_path(path: &str) -> String {
    let p = path.trim();
    let base = std::path::Path::new(p)
        .file_name()
        .map(|b| b.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string());
    base.strip_suffix("_parseAllCycle.json")
        .map(str::to_string)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_like_go() {
        assert_eq!(limits_for_op(" ParseAllTask ").stall, STALL_TIMEOUT);
        assert_eq!(limits_for_op("parselatest").stall, STALL_TIMEOUT);
        assert_eq!(
            limits_for_op("updatetasksparse").wall,
            UPDATE_TASKS_WALL_CLOCK
        );
        assert_eq!(limits_for_op("parse"), JobLimits::default());
    }

    #[test]
    fn cycle_path_round_trips_the_tracker_name() {
        let p = crate::cycle::cycle_path(std::path::Path::new("Data"), "rutor");
        assert_eq!(tracker_from_cycle_path(&p.to_string_lossy()), "rutor");
        assert_eq!(
            tracker_from_cycle_path(" x/kinozal_parseAllCycle.json "),
            "kinozal"
        );
        assert_eq!(tracker_from_cycle_path("rutor_taskParse.json"), "");
    }

    #[test]
    fn second_start_does_not_clobber_the_first() {
        let first = start_job("jobs-test-a", "parsealltask", JobLimits::default());
        let second = start_job("jobs-test-a", "ParseAllTask", JobLimits::default());
        assert!(!second.registered);
        second.finish();
        assert!(sweep_job("jobs-test-a").is_some_and(|j| Arc::ptr_eq(&j, &first)));
        first.finish();
        assert!(sweep_job("jobs-test-a").is_none());
    }

    /// Повторный `finish` не снимает операцию, начатую после первого.
    #[test]
    fn a_late_finish_leaves_the_next_job_alone() {
        let first = start_job("jobs-test-f", "parsealltask", JobLimits::default());
        first.finish();
        let next = start_job("jobs-test-f", "parsealltask", JobLimits::default());
        assert!(next.registered);
        first.finish();
        assert!(sweep_job("jobs-test-f").is_some_and(|j| Arc::ptr_eq(&j, &next)));
        next.finish();
        assert!(sweep_job("jobs-test-f").is_none());
    }

    /// Число страниц обхода — тоже признак жизни (`noteSweepTotal`).
    #[test]
    fn the_sweep_total_counts_as_activity() {
        let limits = JobLimits {
            stall: Duration::from_millis(30),
            wall: Duration::ZERO,
        };
        let job = start_job("jobs-test-g", "parsealltask", limits);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(job.overdue(Instant::now()), "no progress");
        note_sweep_total("jobs-test-g", 3);
        assert_eq!(job.overdue(Instant::now()), "");
        note_sweep_total("jobs-test-g", -1);
        assert_eq!(job.state().pages_total, 3);
        job.finish();
    }

    /// Хуки цикла `parsealltask` (`cycle.rs`) доходят до операции.
    #[test]
    fn cycle_hooks_reach_the_job() {
        let job = start_job("jobs-test-h", "parselatest", JobLimits::default());
        let dir = tempfile::tempdir().unwrap();
        let path = crate::cycle::cycle_path(dir.path(), "jobs-test-h");
        let mut tasks = crate::cycle::Tasks::new();
        tasks.insert(
            "1".into(),
            (0..3)
                .map(|page| crate::cycle::Task {
                    page,
                    ..Default::default()
                })
                .collect(),
        );
        let (cycle, pending) = crate::cycle::begin_cycle_with(&path, &mut tasks, false, |_| false);
        assert_eq!(pending, 3);
        assert_eq!(job.state().pages_total, 3);
        let t = tasks.get_mut("1").unwrap();
        crate::cycle::note_attempt("jobs-test-h", &mut t[0], Some(&cycle), true);
        crate::cycle::note_attempt("jobs-test-h", &mut t[1], Some(&cycle), false);
        assert_eq!(job.state().pages_done, 1);
        job.finish();
    }

    #[test]
    fn progress_and_activity() {
        let job = start_job("jobs-test-b", "parsealltask", JobLimits::default());
        note_sweep_total("jobs-test-b", 4);
        note_sweep_attempt("JOBS-TEST-B", false);
        note_sweep_attempt("jobs-test-b", true);
        let st = running_jobs()
            .into_iter()
            .find(|s| s.id == "jobs-test-b:parsealltask")
            .unwrap();
        assert_eq!(
            (st.pages_done, st.pages_total, st.percent),
            (1, 4, Some(25))
        );
        assert!(
            st.summary.starts_with("1/4 pages · 25% · elapsed "),
            "{}",
            st.summary
        );
        assert!(st.stalls_at.is_none() && st.deadline.is_none());
        job.finish();
    }

    #[test]
    fn overdue_names_the_broken_limit() {
        let limits = JobLimits {
            stall: Duration::from_secs(10),
            wall: Duration::from_secs(100),
        };
        let job = start_job("jobs-test-c", "parsealltask", limits);
        let t0 = job.started;
        assert_eq!(job.overdue(t0 + Duration::from_secs(5)), "");
        assert_eq!(job.overdue(t0 + Duration::from_secs(11)), "no progress");
        assert_eq!(
            job.overdue(t0 + Duration::from_secs(101)),
            "wall-clock limit"
        );
        // Активность отодвигает срок.
        note_sweep_attempt("jobs-test-c", false);
        let last = job.state().last_activity;
        assert_eq!(job.overdue(last + Duration::from_secs(9)), "");
        job.finish();
    }

    #[tokio::test]
    async fn the_watchdog_cancels_a_stalled_sweep() {
        let limits = JobLimits {
            stall: Duration::from_millis(40),
            wall: Duration::ZERO,
        };
        let job = start_job("jobs-test-d", "parsealltask", limits);
        let (tx, rx) = tokio::sync::oneshot::channel();
        job.set_cancel(move || {
            let _ = tx.send(());
        });
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("watchdog never fired")
            .unwrap();
        assert_eq!(job.cancel_reason(), "no progress");
        assert!(
            running_jobs()
                .iter()
                .any(|s| s.id == "jobs-test-d:parsealltask"
                    && s.summary.ends_with("cancelled: no progress"))
        );
        job.finish();
    }

    #[tokio::test]
    async fn activity_keeps_the_watchdog_away() {
        let limits = JobLimits {
            stall: Duration::from_millis(80),
            wall: Duration::ZERO,
        };
        let job = start_job("jobs-test-e", "parsealltask", limits);
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            note_sweep_attempt("jobs-test-e", false);
        }
        assert_eq!(job.cancel_reason(), "");
        job.finish();
    }

    #[tokio::test]
    async fn a_cancel_set_after_the_verdict_runs_at_once() {
        let job = start_job(
            "jobs-test-f",
            "updatetasksparse",
            JobLimits {
                stall: Duration::ZERO,
                wall: Duration::from_millis(1),
            },
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(job.cancel_reason(), "wall-clock limit");
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = fired.clone();
        job.set_cancel(move || f.store(true, std::sync::atomic::Ordering::SeqCst));
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
        job.finish();
    }
}
