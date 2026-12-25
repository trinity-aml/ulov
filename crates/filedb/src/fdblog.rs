//! Журнал изменений базы (`logFdb`) — порт `filedb/fdblog.go` из jacred-go.
//!
//! Каждое сохранение бакета сравнивается с прежней версией, и каждая
//! добавленная, изменённая или убранная запись — строка JSON в
//! `Data/log/fdb.ГГГГ-ММ-ДД.log` (дата — местная, файл меняется на первой
//! записи после полуночи):
//! `{"bucket":…,"existing":…,"incoming":…,"ts":…,"url":…}`. У новой записи нет
//! `existing`, у убранной — `incoming`; у записи `null` — тоже нет.
//!
//! Строки копятся в буфере на 64 КиБ и уходят на диск через 2 с после первой
//! из них, при [`FdbLog::flush`] и при закрытии. После каждой записи индекса
//! [`FdbLog::cleanup`] удаляет старые файлы: по возрасту, по числу и по
//! общему размеру.
//!
//! Осознанное отличие от Go: запись сравнивается по значениям, без типов.
//! Go сравнивает поля через `fmt.Sprintf("%v")`, а размер, прочитанный с
//! диска, — float64 (`1.073741824e+09`), пересчитанный при сохранении —
//! int64 (`1073741824`). Поэтому у Go каждое сохранение бакета, прочитанного с
//! диска, пишет в журнал все его раздачи от мегабайта как изменённые, хотя
//! в них ничего не поменялось (`existing` и `incoming` совпадают).

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ulov_config::UnixMode;

use crate::gojson;
use crate::gotime::{self, GoTime};
use crate::lock;
use crate::value::{self, Bucket, Torrent};

const FLUSH_DELAY: Duration = Duration::from_secs(2);
const BUF_SIZE: usize = 64 * 1024;

/// Журнал изменений бакетов (`FdbLogger`).
pub struct FdbLog {
    dir: PathBuf,
    retention_days: i64,
    max_size_mb: i64,
    max_files: i64,
    flush_delay: Duration,
    /// Сегодняшняя местная дата `ГГГГ-ММ-ДД`; в тестах подменяется.
    today: fn() -> String,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    w: Option<BufWriter<File>>,
    /// Дата открытого файла, `ГГГГ-ММ-ДД`; пусто — файл не открыт.
    cur_date: String,
    /// Номер отложенной записи буфера на диск; `None` — её нет (`timer == nil`).
    timer: Option<u64>,
    timers: u64,
}

impl State {
    /// `closeFileLocked`.
    fn close_file(&mut self) {
        self.timer = None;
        if let Some(mut w) = self.w.take() {
            let _ = w.flush();
        }
    }

    /// `flushLocked`.
    fn flush(&mut self) {
        self.timer = None;
        if let Some(w) = &mut self.w {
            let _ = w.flush();
        }
    }
}

impl FdbLog {
    /// `NewFdbLogger`: каталог журнала (обычно `Data/log`) и пределы хранения;
    /// 0 и меньше — предела нет.
    pub fn new(
        dir: impl Into<PathBuf>,
        retention_days: i64,
        max_size_mb: i64,
        max_files: i64,
    ) -> FdbLog {
        FdbLog {
            dir: dir.into(),
            retention_days,
            max_size_mb,
            max_files,
            flush_delay: FLUSH_DELAY,
            today: gotime::local_date_iso_today,
            state: Arc::default(),
        }
    }

    /// `LogBucketChanges`: строки о записях, которые появились, изменились или
    /// пропали. Сначала записи нового бакета, затем убранные, обе части — по
    /// адресу (у Go — обход карты).
    pub fn log_bucket_changes(&self, key: &str, old: &Bucket, new: &Bucket) {
        for (url, new_t) in new {
            match old.get(url) {
                None => self.write_entry(key, url, None, new_t.as_deref()),
                Some(old_t) => {
                    if !torrents_equal(old_t.as_deref(), new_t.as_deref()) {
                        self.write_entry(key, url, old_t.as_deref(), new_t.as_deref());
                    }
                }
            }
        }
        for (url, old_t) in old {
            if !new.contains_key(url) {
                self.write_entry(key, url, old_t.as_deref(), None);
            }
        }
    }

    fn write_entry(
        &self,
        key: &str,
        url: &str,
        existing: Option<&Torrent>,
        incoming: Option<&Torrent>,
    ) {
        let mut line = String::from("{\"bucket\":");
        gojson::write_string(&mut line, key);
        if let Some(t) = existing {
            line.push_str(",\"existing\":");
            gojson::write_object(&mut line, t.iter());
        }
        if let Some(t) = incoming {
            line.push_str(",\"incoming\":");
            gojson::write_object(&mut line, t.iter());
        }
        line.push_str(",\"ts\":");
        gojson::write_string(&mut line, &gotime::format_rfc3339_utc(GoTime::now()));
        line.push_str(",\"url\":");
        gojson::write_string(&mut line, url);
        line.push_str("}\n");

        let mut st = lock(&self.state);
        if self.ensure_open(&mut st).is_err() {
            return;
        }
        if let Some(w) = &mut st.w {
            let _ = w.write_all(line.as_bytes());
        }
        self.schedule_flush(&mut st);
    }

    /// `ensureOpenLocked`: открывает сегодняшний файл (или переходит на него).
    fn ensure_open(&self, st: &mut State) -> std::io::Result<()> {
        let today = (self.today)();
        if st.w.is_some() && st.cur_date == today {
            return Ok(());
        }
        st.close_file();
        DirBuilder::new()
            .recursive(true)
            .unix_mode(0o755)
            .create(&self.dir)?;
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .unix_mode(0o644)
            .open(self.dir.join(format!("fdb.{today}.log")))?;
        st.w = Some(BufWriter::with_capacity(BUF_SIZE, f));
        st.cur_date = today;
        Ok(())
    }

    /// `scheduleFlushLocked`: буфер уйдёт на диск через 2 с после первой строки.
    fn schedule_flush(&self, st: &mut State) {
        if st.timer.is_some() {
            return;
        }
        st.timers += 1;
        let id = st.timers;
        st.timer = Some(id);
        let state = Arc::clone(&self.state);
        let delay = self.flush_delay;
        let spawned = std::thread::Builder::new()
            .name("fdblog-flush".into())
            .spawn(move || {
                std::thread::sleep(delay);
                let mut st = lock(&state);
                // Отложенную запись отменили (`timer.Stop`): буфер уже записан.
                if st.timer == Some(id) {
                    st.flush();
                }
            });
        if spawned.is_err() {
            st.flush();
        }
    }

    /// `Flush`: буфер на диск, файл остаётся открытым.
    pub fn flush(&self) {
        lock(&self.state).flush();
    }

    /// `Close`: буфер на диск и файл закрыт; следующая строка откроет его снова.
    pub fn close(&self) {
        let mut st = lock(&self.state);
        st.close_file();
        st.cur_date.clear();
    }

    /// `CleanupLogs`: удаляет файлы `fdb.*.log` старше `retention_days` дней
    /// (по времени изменения), затем самые старые по имени сверх `max_files` и
    /// сверх `max_size_mb` мегабайт в сумме. Если удалён открытый файл, он
    /// закрывается, и следующая строка создаст его заново.
    pub fn cleanup(&self) {
        let mut st = lock(&self.state);
        st.flush();
        let current = (!st.cur_date.is_empty()).then(|| format!("fdb.{}.log", st.cur_date));
        if self.remove_old(current.as_deref()) {
            st.close_file();
            st.cur_date.clear();
        }
    }

    /// Удаление по трём пределам; `true` — среди удалённых был `current`.
    fn remove_old(&self, current: Option<&str>) -> bool {
        let mut current_deleted = false;
        let mut delete = |name: &OsStr| {
            let _ = fs::remove_file(self.dir.join(name));
            current_deleted |= current.is_some_and(|c| name == c);
        };

        let Some(files) = log_files(&self.dir) else {
            return false;
        };
        if self.retention_days > 0
            && let Some(cutoff) = days_ago(self.retention_days)
        {
            for (name, entry) in &files {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.modified().is_ok_and(|m| m < cutoff) {
                    delete(name);
                }
            }
        }

        // После удалений — заново.
        if let Some(mut files) = log_files(&self.dir) {
            if self.max_files > 0 && files.len() as i64 > self.max_files {
                let extra = files.len() - self.max_files as usize;
                for (name, _) in files.drain(..extra) {
                    delete(&name);
                }
            }
            if self.max_size_mb > 0 {
                let max_bytes = self.max_size_mb.wrapping_mul(1024 * 1024);
                let mut total: i64 = files
                    .iter()
                    .filter_map(|(_, e)| e.metadata().ok())
                    .map(|m| m.len() as i64)
                    .sum();
                let mut files = files.into_iter();
                while total > max_bytes {
                    let Some((name, entry)) = files.next() else {
                        break;
                    };
                    if let Ok(meta) = entry.metadata() {
                        total -= meta.len() as i64;
                    }
                    delete(&name);
                }
            }
        }
        current_deleted
    }
}

/// Файлы журнала в каталоге по имени: не каталоги, имя `fdb.*.log` (`fdb.log`
/// тоже, как у Go). `None` — каталог не читается.
fn log_files(dir: &Path) -> Option<Vec<(OsString, fs::DirEntry)>> {
    let mut files: Vec<(OsString, fs::DirEntry)> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        .map(|e| (e.file_name(), e))
        .filter(|(n, _)| {
            let n = n.as_encoded_bytes();
            n.starts_with(b"fdb.") && n.ends_with(b".log")
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Some(files)
}

/// `time.Now().AddDate(0, 0, -days)` по местному календарю. Если дата вне
/// диапазона (у jiff — около 20 000 лет), удалять по возрасту нечего:
/// у Go граница уходит так же далеко в прошлое.
fn days_ago(days: i64) -> Option<SystemTime> {
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
    let span = jiff::Span::new().try_days(days.checked_neg()?).ok()?;
    let then = now.checked_add(span).ok()?.timestamp();
    let (secs, nanos) = (then.as_second(), then.subsec_nanosecond());
    let at = if secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs as u64, 0))?
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::new(secs.unsigned_abs(), 0))?
    };
    at.checked_add(Duration::from_nanos(u64::try_from(nanos).ok()?))
}

/// `torrentDetailsEqual`: столько же полей, и у каждого `%v` тот же. Запись
/// `null` — пустая карта, как у Go.
fn torrents_equal(a: Option<&Torrent>, b: Option<&Torrent>) -> bool {
    let len = |t: Option<&Torrent>| t.map_or(0, |t| t.len());
    if len(a) != len(b) {
        return false;
    }
    let (Some(a), Some(b)) = (a, b) else {
        return true;
    };
    a.iter().all(|(k, va)| {
        b.get(k)
            .is_some_and(|vb| value::go_sprint(va) == value::go_sprint(vb))
    })
}

#[cfg(test)]
#[path = "fdblog_tests.rs"]
mod tests;
