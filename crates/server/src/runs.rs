//! Итоги запусков `/cron/<трекер>/<операция>` — порт `runStore` и
//! `recordCronRuns` из `server/trackerstatus.go` jacred-go. Хранится последний
//! запуск каждой операции каждого трекера, в `Data/temp/tracker_runs.json`.
//!
//! Итог берётся из JSON-ответа маршрута, а не из парсера: у каждого парсера
//! своя структура результата, а ответы уже приведены к одному виду.
//! Обход, который остановил сторожевой таймер (`ulov_cron::jobs`),
//! записывается со статусом `canceled` и причиной в `error`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::Deserialize;
use serde_json::Value;
use ulov_filedb::gotime::{self, GoTime};

use crate::gojson::{format_float, write_string};

/// Один запуск (`TrackerRun`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct TrackerRun {
    pub tracker: String,
    pub op: String,
    pub at: String,
    pub seconds: f64,
    pub http: i64,
    pub status: String,
    pub error: String,
    pub fetched: i64,
    pub added: i64,
    pub updated: i64,
    pub skipped: i64,
    pub failed: i64,
}

impl TrackerRun {
    /// Запуск по ответу маршрута: код, тело и время начала.
    pub fn from_reply(
        tracker: &str,
        op: &str,
        started: GoTime,
        seconds: f64,
        http: u16,
        body: &Value,
    ) -> TrackerRun {
        let s = |k: &str| {
            body.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let n = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| body.get(*k).and_then(Value::as_f64))
                .map_or(0, |f| f as i64)
        };
        let mut status = s("status");
        // Операции, которые возвращают строку, отвечают {"status":"ok","text":"work"},
        // когда обход уже идёт: это «занято», а не успешный запуск без раздач.
        if s("text") == "work" && status == "ok" {
            status = "work".into();
        }
        TrackerRun {
            tracker: tracker.into(),
            op: op.into(),
            at: gotime::format_rfc3339_nano(started),
            seconds,
            http: i64::from(http),
            status,
            error: s("error"),
            // Девятнадцать парсеров пишут "fetched", четыре — "parsed".
            fetched: n(&["fetched", "parsed"]),
            added: n(&["added"]),
            updated: n(&["updated"]),
            skipped: n(&["skipped"]),
            failed: n(&["failed"]),
        }
    }

    /// `Ok`: запуск, на который человеку можно не смотреть.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.http)
            && self.error.is_empty()
            && self.status != "error"
            && self.status != ulov_cron::STATUS_WORK_LOGIN
    }

    /// `json.Marshal(TrackerRun)`: поля в порядке структуры, `error` — если не пуст.
    pub(crate) fn write_json(&self, out: &mut String) {
        out.push_str("{\"tracker\":");
        write_string(out, &self.tracker);
        out.push_str(",\"op\":");
        write_string(out, &self.op);
        out.push_str(",\"at\":");
        write_string(out, &self.at);
        out.push_str(",\"seconds\":");
        out.push_str(&format_float(self.seconds));
        out.push_str(&format!(",\"http\":{}", self.http));
        out.push_str(",\"status\":");
        write_string(out, &self.status);
        if !self.error.is_empty() {
            out.push_str(",\"error\":");
            write_string(out, &self.error);
        }
        out.push_str(&format!(
            ",\"fetched\":{},\"added\":{},\"updated\":{},\"skipped\":{},\"failed\":{}}}",
            self.fetched, self.added, self.updated, self.skipped, self.failed
        ));
    }
}

/// Последние запуски: трекер → операция → запуск.
pub struct RunStore {
    runs: Mutex<BTreeMap<String, BTreeMap<String, TrackerRun>>>,
    path: Option<PathBuf>,
}

impl RunStore {
    /// Хранилище в `<data>/temp/tracker_runs.json`; то, что там уже есть, читается.
    pub fn new(data_dir: &Path) -> RunStore {
        let path = data_dir.join("temp").join("tracker_runs.json");
        let mut runs: BTreeMap<String, BTreeMap<String, TrackerRun>> = BTreeMap::new();
        if let Ok(b) = std::fs::read(&path)
            && let Ok(flat) = serde_json::from_slice::<Vec<TrackerRun>>(&b)
        {
            for mut r in flat {
                // Go читает `at` во время и пишет его обратно в своём виде.
                if let Some((t, offset)) = gotime::parse_rfc3339_zoned(&r.at) {
                    r.at = gotime::format_rfc3339_nano_at(t, offset);
                }
                runs.entry(r.tracker.clone())
                    .or_default()
                    .insert(r.op.clone(), r);
            }
        }
        RunStore {
            runs: Mutex::new(runs),
            path: Some(path),
        }
    }

    /// Запоминает запуск и переписывает файл.
    ///
    /// Ответ `work` значит, что идёт предыдущий запуск, а этот ничего не
    /// сделал. Он не затирает настоящий итог, если тот уже есть: иначе за
    /// многочасовой обход сотня таких ответов похоронила бы его.
    pub fn record(&self, run: TrackerRun) {
        let body = {
            let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
            let ops = runs.entry(run.tracker.clone()).or_default();
            if run.status == "work" && ops.contains_key(&run.op) {
                return;
            }
            ops.insert(run.op.clone(), run);
            let mut out = String::from("[");
            for (i, r) in runs.values().flat_map(BTreeMap::values).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                r.write_json(&mut out);
            }
            out.push(']');
            out
        };
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_file_name("tracker_runs.json.tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Запуски трекера, новые первыми (`forTracker`).
    pub fn for_tracker(&self, tracker: &str) -> Vec<TrackerRun> {
        let runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<TrackerRun> = runs
            .get(tracker)
            .map(|ops| ops.values().cloned().collect())
            .unwrap_or_default();
        let at = |r: &TrackerRun| gotime::parse_rfc3339_strict(&r.at).unwrap_or(gotime::ZERO);
        out.sort_by_key(|r| std::cmp::Reverse(at(r)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn records_go_shape_and_keeps_real_result_over_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let at = GoTime::from_unix(1_800_000_000, 5);
        let ok = TrackerRun::from_reply(
            "anibelka",
            "parse",
            at,
            1.5,
            200,
            &json!({"status": "ok", "fetched": 3, "added": 2, "updated": 0, "skipped": 1, "failed": 0, "text": "x"}),
        );
        store.record(ok.clone());
        let work = TrackerRun::from_reply(
            "anibelka",
            "parse",
            at,
            0.0,
            200,
            &json!({"status": "ok", "text": "work"}),
        );
        assert_eq!(work.status, "work");
        store.record(work);
        let err = TrackerRun::from_reply(
            "anibelka",
            "parselatest",
            at,
            2e-7,
            500,
            &json!({"status": "error", "error": "a<b"}),
        );
        store.record(err);
        let file = std::fs::read_to_string(dir.path().join("temp/tracker_runs.json")).unwrap();
        assert_eq!(
            file,
            concat!(
                r#"[{"tracker":"anibelka","op":"parse","at":"2027-01-15T08:00:00.000000005Z","seconds":1.5,"http":200,"status":"ok","fetched":3,"added":2,"updated":0,"skipped":1,"failed":0},"#,
                r#"{"tracker":"anibelka","op":"parselatest","at":"2027-01-15T08:00:00.000000005Z","seconds":2e-7,"http":500,"status":"error","error":"a\u003cb","fetched":0,"added":0,"updated":0,"skipped":0,"failed":0}]"#
            )
        );
        // Перечитанный файл даёт те же запуски.
        let again = RunStore::new(dir.path());
        let runs = again.for_tracker("anibelka");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs.iter().find(|r| r.op == "parse"), Some(&ok));
    }

    #[test]
    fn parsed_counts_as_fetched() {
        let r = TrackerRun::from_reply(
            "anidub",
            "parse",
            GoTime::now(),
            0.0,
            200,
            &json!({"status": "ok", "parsed": 7}),
        );
        assert_eq!(r.fetched, 7);
    }
}
