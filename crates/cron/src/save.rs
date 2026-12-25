//! Запись раздач парсера в базу (`saveTorrents` парсеров jacred-go) и журнал
//! `Data/log/<трекер>.log` (`core/parserlog.go`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use ulov_filedb::{Db, Draft, GoTime, Torrent, as_string, find_by_tracker_id, merge_torrent};

/// Журнал парсера: строка на раздачу, `время | действие | url | title`.
///
/// Отличие от Go: строка дописывается в файл сразу, а не через буфер со
/// сбросом раз в 2 с. Строк — десятки на страницу, буфер ничего не даёт, а
/// при остановке процесса ничего не теряется.
pub struct ParserLog {
    path: Option<PathBuf>,
}

impl ParserLog {
    /// `NewParserLog`: `enabled` — `log_parsers` в конфиге и `log` у трекера.
    pub fn new(tracker: &str, log_dir: &Path, enabled: bool) -> ParserLog {
        ParserLog {
            path: enabled.then(|| log_dir.join(format!("{tracker}.log"))),
        }
    }

    pub fn added(&self, url: &str, title: &str) {
        self.write("added  ", url, title);
    }

    pub fn updated(&self, url: &str, title: &str) {
        self.write("updated", url, title);
    }

    pub fn skipped(&self, url: &str, title: &str) {
        self.write("skipped", url, title);
    }

    pub fn failed(&self, url: &str, title: &str) {
        self.write("failed ", url, title);
    }

    fn write(&self, action: &str, url: &str, title: &str) {
        let Some(path) = &self.path else { return };
        let ts = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let line = format!("{ts} | {action} | {url} | {title}\n");
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// Итог записи страницы.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Saved {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// `saveTorrents`: каждую раздачу — в бакет по `name`/`originalname`, через
/// [`merge_torrent`] с тем, что там уже есть. Запись того же трекера с тем же
/// номером раздачи под старым адресом переносится на новый. Бакеты, в которых
/// что-то изменилось, сохраняются. Ошибка — только негодный бакет.
///
/// Вызывать вне асинхронного потока: бакеты читаются с диска.
pub fn save_torrents(
    db: &Db,
    tracker: &str,
    torrents: Vec<Torrent>,
    tracks_attempt: i64,
    plog: &ParserLog,
) -> Result<Saved, String> {
    save_torrents_impl(db, tracker, torrents, tracks_attempt, plog, false)
}

/// Вариант `saveTorrents` subsplease: время бакета берётся из итогового
/// `updateTime` последней изменённой записи, а не из времени сохранения.
pub(crate) fn save_torrents_at_record_time(
    db: &Db,
    tracker: &str,
    torrents: Vec<Torrent>,
    tracks_attempt: i64,
    plog: &ParserLog,
) -> Result<Saved, String> {
    save_torrents_impl(db, tracker, torrents, tracks_attempt, plog, true)
}

fn save_torrents_impl(
    db: &Db,
    tracker: &str,
    torrents: Vec<Torrent>,
    tracks_attempt: i64,
    plog: &ParserLog,
    record_time: bool,
) -> Result<Saved, String> {
    let mut n = Saved::default();
    let mut buckets: BTreeMap<String, Draft> = BTreeMap::new();
    let mut changed: BTreeMap<String, GoTime> = BTreeMap::new();
    for incoming in torrents {
        let key = db_key(&incoming);
        if key.trim().is_empty() || key == ":" {
            n.skipped += 1;
            continue;
        }
        if !buckets.contains_key(&key) {
            let b = db.open_draft(&key).map_err(|e| e.to_string())?;
            buckets.insert(key.clone(), b);
        }
        let bucket = buckets.get_mut(&key).expect("bucket");
        let url = as_string(incoming.get("url")).into_owned();
        if url.trim().is_empty() {
            n.skipped += 1;
            continue;
        }
        // Как в Go: запись в бакете меняется на месте, поэтому существующая
        // возвращается туда и без изменений, а перенесённая со старого адреса
        // уходит из-под него в любом случае.
        let (existing, present) = match bucket.get(&url) {
            Some(t) => (t.clone(), true),
            None => match find_by_tracker_id(bucket, tracker, &url) {
                Some(old) => (bucket.remove(&old).flatten(), false),
                None => (None, false),
            },
        };
        let had_record = existing.is_some();
        let r = merge_torrent(existing, &incoming, tracks_attempt);
        if !r.changed {
            if present
                && had_record
                && let Some(t) = r.torrent
            {
                bucket.insert(url, Some(t));
            }
            n.skipped += 1;
            continue;
        }
        let when = if record_time {
            r.torrent
                .as_ref()
                .and_then(|torrent| {
                    ulov_filedb::gotime::parse_rfc3339_strict(&as_string(torrent.get("updateTime")))
                })
                .unwrap_or_else(GoTime::now)
        } else {
            GoTime::now()
        };
        bucket.insert(url.clone(), r.torrent);
        changed.insert(key, when);
        let title = as_string(incoming.get("title"));
        if r.is_new {
            plog.added(&url, &title);
            n.added += 1;
        } else {
            plog.updated(&url, &title);
            n.updated += 1;
        }
    }
    for (key, when) in changed {
        if let Some(b) = buckets.remove(&key) {
            db.save_draft(&key, b, when);
        }
    }
    Ok(n)
}

/// `KeyDb(name, originalname)`.
fn db_key(t: &Torrent) -> String {
    ulov_filedb::name_to_hash(&as_string(t.get("name")), &as_string(t.get("originalname")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn rec(v: Value) -> Torrent {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn adds_updates_and_skips() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::new(ulov_config::Config::defaults(), dir.path());
        let plog = ParserLog::new("t", &dir.path().join("log"), true);
        let row = json!({"trackerName": "t", "types": ["anime"], "url": "u1", "title": "Т 1080p",
            "magnet": "magnet:?xt=urn:btih:aa", "name": "Т", "originalname": "T", "sid": 1,
            "sizeName": "1 GB", "_sn": "т", "_so": "t"});
        let n = save_torrents(&db, "t", vec![rec(row.clone())], 5, &plog).unwrap();
        assert_eq!(
            n,
            Saved {
                added: 1,
                ..Saved::default()
            }
        );
        let b = db.open_read("т:t").unwrap();
        let t = b["u1"].as_ref().unwrap();
        // save_bucket досчитал вычисляемые поля.
        assert_eq!(t["quality"], json!(1080));
        assert_eq!(t["size"], json!(1_073_741_824i64));

        let n = save_torrents(&db, "t", vec![rec(row.clone())], 5, &plog).unwrap();
        assert_eq!(
            n,
            Saved {
                skipped: 1,
                ..Saved::default()
            }
        );
        let mut row2 = row;
        row2["sid"] = json!(9);
        let n = save_torrents(&db, "t", vec![rec(row2)], 5, &plog).unwrap();
        assert_eq!(
            n,
            Saved {
                updated: 1,
                ..Saved::default()
            }
        );
        assert_eq!(
            db.open_read("т:t").unwrap()["u1"].as_ref().unwrap()["sid"],
            json!(9)
        );

        let log = std::fs::read_to_string(dir.path().join("log/t.log")).unwrap();
        let actions: Vec<&str> = log
            .lines()
            .map(|l| l.split(" | ").nth(1).unwrap())
            .collect();
        assert_eq!(actions, ["added  ", "updated"]);
    }

    #[test]
    fn rows_without_key_or_url_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::new(ulov_config::Config::defaults(), dir.path());
        let plog = ParserLog::new("t", dir.path(), false);
        let rows = vec![
            rec(json!({"name": "!!!", "url": "u"})),
            rec(json!({"name": "a", "url": " "})),
            rec(json!({"name": "a", "url": "u", "types": ["anime"]})),
        ];
        let n = save_torrents(&db, "t", rows, 5, &plog).unwrap();
        assert_eq!(n.skipped, 3);
        assert!(!dir.path().join("t.log").exists());
    }
}
