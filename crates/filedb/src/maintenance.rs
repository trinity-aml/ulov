//! Служебные обходы базы для `/dev/*`: `FindCorrupt`, `RemoveNullValues`,
//! `FindDuplicateKeys`, `FindEmptySearchFields`, `MigrateTorrentToNewKey`
//! (`filedb/admin.go`) и восстановление бакетов из ежедневных снимков
//! (`filedb/restore.go`).
//!
//! Ключи обходятся по порядку, записи бакета — по адресу. У Go это обход карт,
//! поэтому выборки (`sample`) при числе находок больше размера выборки у него
//! случайны, а здесь — первые по порядку.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::bucket::{self, BucketError, TMP_SUFFIX};
use crate::db::Db;
use crate::gotime::{self, GoTime};
use crate::index::Key;
use crate::value::{Torrent, as_string, torrent_time};
use crate::{fsutil, gostr, read, write};

/// Снимок одного дня для одного бакета (`SnapshotCandidate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotCandidate {
    pub date: String,
    pub path: String,
    pub readable: bool,
    pub records: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Итог восстановления одного ключа (`BucketRestoreOutcome`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BucketRestoreOutcome {
    pub key: String,
    pub restored: bool,
    #[serde(rename = "restoredFrom", skip_serializing_if = "String::is_empty")]
    pub restored_from: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub records: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Текст ошибки чтения бакета, как у Go: `open <путь>: <текст errno>` у ошибки
/// файла; у порчи gzip и JSON — общее начало, а причина — от flate2 и serde.
pub fn go_bucket_error(e: &BucketError) -> String {
    match e {
        // Каталог Go открывает, а ошибку даёт первое чтение (`gzip.NewReader`).
        BucketError::Io { path, source } if source.kind() == io::ErrorKind::IsADirectory => {
            format!(
                "filedb: {p} is not readable as gzip: read {p}: {}",
                go_errno_text(source),
                p = path.display()
            )
        }
        BucketError::Io { path, source } => {
            format!("open {}: {}", path.display(), go_errno_text(source))
        }
        other => other.to_string(),
    }
}

/// Текст errno, как у `syscall.Errno.Error()`: strerror со строчной первой буквой.
pub fn go_errno_text(e: &io::Error) -> String {
    let text = e.to_string();
    let text = match e.raw_os_error() {
        Some(code) => text
            .strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&text)
            .to_string(),
        None => text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => text,
    }
}

fn sample_entry(key: &str, url: &str, t: &Torrent, fields: &[&str]) -> Value {
    let mut m = Map::new();
    m.insert("fdbKey".into(), Value::String(key.to_owned()));
    m.insert("url".into(), Value::String(url.to_owned()));
    for f in fields {
        m.insert((*f).into(), t.get(*f).cloned().unwrap_or(Value::Null));
    }
    Value::Object(m)
}

fn counted(count: usize, sample: Vec<Value>) -> Value {
    json!({"count": count, "sample": sample})
}

/// Только цифры ASCII, и хотя бы одна (`allDigits`).
fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

impl Db {
    /// Ключи индекса по порядку (`UnorderedMasterEntries` без случайного порядка).
    pub fn sorted_master_keys(&self) -> Vec<Key> {
        let mut keys = self.master_keys_where(|_| true);
        keys.sort_unstable();
        keys
    }

    /// Есть ли у ключа сохранённая, но не записанная на диск версия.
    pub fn has_unflushed(&self, key: &str) -> bool {
        read(&self.dirty).contains_key(key)
    }

    /// `FindCorrupt`: бакеты, которые не читаются (нет файла — не порча), записи
    /// `null` и записи без трекера, имени или оригинального имени.
    pub fn find_corrupt(&self, sample_size: i64) -> Value {
        let sample_size = if sample_size <= 0 {
            20
        } else {
            sample_size as usize
        };
        let mut total = 0usize;
        let (mut unreadable, mut unreadable_sample) = (0usize, Vec::new());
        let (mut nulls, mut null_sample) = (0usize, Vec::new());
        let (mut no_tracker, mut no_tracker_sample) = (0usize, Vec::new());
        let (mut no_name, mut no_name_sample) = (0usize, Vec::new());
        let (mut no_orig, mut no_orig_sample) = (0usize, Vec::new());
        for key in self.sorted_master_keys() {
            let bucket = match self.open_read_no_cache(&key) {
                Ok(b) => b,
                Err(e) => {
                    if !e.is_not_found() {
                        unreadable += 1;
                        if unreadable_sample.len() < sample_size {
                            unreadable_sample.push(json!({
                                "fdbKey": key,
                                "path": self.path_db(&key).display().to_string(),
                                "error": go_bucket_error(&e),
                            }));
                        }
                    }
                    continue;
                }
            };
            for (url, t) in &bucket {
                total += 1;
                let Some(t) = t else {
                    nulls += 1;
                    if null_sample.len() < sample_size {
                        null_sample.push(json!({"fdbKey": key, "url": url}));
                    }
                    continue;
                };
                let blank = |f: &str| as_string(t.get(f)).trim().is_empty();
                for (field, count, sample) in [
                    ("trackerName", &mut no_tracker, &mut no_tracker_sample),
                    ("name", &mut no_name, &mut no_name_sample),
                    ("originalname", &mut no_orig, &mut no_orig_sample),
                ] {
                    if blank(field) {
                        *count += 1;
                        if sample.len() < sample_size {
                            sample.push(sample_entry(&key, url, t, &["title"]));
                        }
                    }
                }
            }
        }
        json!({
            "ok": true,
            "totalFdbKeys": self.master_keys_where(|_| true).len(),
            "totalTorrents": total,
            "corrupt": {
                "unreadableBucket": counted(unreadable, unreadable_sample),
                "nullValue": counted(nulls, null_sample),
                "missingName": counted(no_name, no_name_sample),
                "missingOriginalname": counted(no_orig, no_orig_sample),
                "missingTrackerName": counted(no_tracker, no_tracker_sample),
            },
        })
    }

    /// `RemoveNullValues`: убирает записи `null`; возвращает (сколько записей,
    /// сколько бакетов).
    ///
    /// Осознанные отличия от Go. Go пишет файл мимо несохранённой версии и кэша и
    /// затем перечитывает индекс с диска (`RebuildIndexes`). Поэтому у бакета,
    /// который ждёт записи, `null` возвращаются при ближайшей записи на диск, кэш
    /// ещё отдаёт старую версию, а всё сохранённое после последней записи
    /// `masterDb.bz` пропадает из поиска. Здесь бакет меняется под замком своего
    /// ключа там, где лежит последняя версия, а индекс не трогается.
    pub fn remove_null_values(&self) -> io::Result<(usize, usize)> {
        let (mut removed, mut affected) = (0usize, 0usize);
        for key in self.sorted_master_keys() {
            let guard = self.lock_key(&key);
            let path = self.path_db(&key);
            let pending = read(&self.dirty).get(&*key).cloned();
            let mut bucket = match &pending {
                Some(b) => (**b).clone(),
                None => match bucket::read_bucket_file(&path) {
                    Ok(b) => b,
                    Err(_) => continue,
                },
            };
            let before = bucket.len();
            bucket.retain(|_, t| t.is_some());
            let here = before - bucket.len();
            if here == 0 {
                continue;
            }
            if pending.is_some() {
                write(&self.dirty).insert(key.to_string(), Arc::new(bucket));
            } else {
                bucket::write_bucket_file(&path, &bucket)?;
            }
            self.bucket_changed(&key, &path);
            drop(guard);
            removed += here;
            affected += 1;
        }
        if affected > 0 {
            self.save_changes_to_file_now()?;
        }
        Ok((removed, affected))
    }

    /// `FindDuplicateKeys`: ключи, у которых имя и оригинальное имя совпадают без
    /// учёта регистра; `exclude_numeric` пропускает имена из одних цифр, `tracker`
    /// оставляет бакеты, где есть запись этого трекера.
    pub fn find_duplicate_keys(&self, tracker: &str, exclude_numeric: bool) -> Value {
        let tracker = tracker.trim();
        let mut keys = Vec::new();
        for key in self.sorted_master_keys() {
            let (name, orig) = key.split_once(':').unwrap_or((&key, ""));
            if !key.contains(':') || !gostr::equal_fold(name, orig) {
                continue;
            }
            if exclude_numeric && all_digits(name) {
                continue;
            }
            let Ok(bucket) = self.open_read_no_cache(&key) else {
                continue;
            };
            if !tracker.is_empty()
                && !bucket.values().any(|t| {
                    let name = t.as_ref().and_then(|t| t.get("trackerName"));
                    gostr::equal_fold(&as_string(name), tracker)
                })
            {
                continue;
            }
            keys.push(json!({"key": key, "count": bucket.len()}));
        }
        json!({"ok": true, "count": keys.len(), "keys": keys})
    }

    /// `FindEmptySearchFields`: записи с пустым `_sn`, `_so` или обоими.
    pub fn find_empty_search_fields(&self, sample_size: i64) -> Value {
        let sample_size = if sample_size <= 0 {
            20
        } else {
            sample_size as usize
        };
        let mut total = 0usize;
        let (mut sn, mut sn_sample) = (0usize, Vec::new());
        let (mut so, mut so_sample) = (0usize, Vec::new());
        let (mut both, mut both_sample) = (0usize, Vec::new());
        for key in self.sorted_master_keys() {
            let Ok(bucket) = self.open_read_no_cache(&key) else {
                continue;
            };
            for (url, t) in &bucket {
                total += 1;
                let Some(t) = t else {
                    continue;
                };
                let empty_sn = as_string(t.get("_sn")).trim().is_empty();
                let empty_so = as_string(t.get("_so")).trim().is_empty();
                let (count, sample) = match (empty_sn, empty_so) {
                    (true, true) => (&mut both, &mut both_sample),
                    (true, false) => (&mut sn, &mut sn_sample),
                    (false, true) => (&mut so, &mut so_sample),
                    (false, false) => continue,
                };
                *count += 1;
                if sample.len() < sample_size {
                    sample.push(sample_entry(
                        &key,
                        url,
                        t,
                        &["title", "name", "originalname"],
                    ));
                }
            }
        }
        json!({
            "ok": true,
            "totalFdbKeys": self.master_keys_where(|_| true).len(),
            "totalTorrents": total,
            "emptySearchFields": {
                "emptySn": counted(sn, sn_sample),
                "emptySo": counted(so, so_sample),
                "emptyBoth": counted(both, both_sample),
                "total": sn + so + both,
            },
        })
    }

    /// `MigrateTorrentToNewKey`: дописывает запись в бакет `new_key`; убрать её из
    /// прежнего — дело вызывающего. Время бакета — `updateTime` записи.
    ///
    /// Адрес — поле `url`, а если его нет — `url_key`, адрес, под которым запись
    /// лежала. Go в этом случае запись не переносит, а вызывающий её уже убрал:
    /// запись пропадает.
    ///
    /// Не вызывайте с замком ключа на руках: Go-шные `/dev/fix*` так делают, и если
    /// оба ключа попадут в одну группу замков, процесс зависает.
    pub fn migrate_torrent_to_new_key(
        &self,
        t: Arc<Torrent>,
        url_key: &str,
        new_key: &str,
    ) -> Result<(), BucketError> {
        if new_key.is_empty() || !new_key.contains(':') {
            return Ok(());
        }
        let (mut bucket, guard) = self.open_read_or_empty_locked(new_key)?;
        let url = match as_string(t.get("url")) {
            u if u.is_empty() => url_key.to_owned(),
            u => u.into_owned(),
        };
        if url.is_empty() {
            return Ok(());
        }
        let at = torrent_time(&t, "updateTime");
        bucket.insert(url, Some(t));
        self.save_bucket_locked(&guard, new_key, bucket, at);
        Ok(())
    }

    /// `SnapshotsForKey`: все снимки с этим бакетом, от новых к старым; у каждого —
    /// читается ли копия и сколько в ней записей.
    pub fn snapshots_for_key(&self, key: &str) -> Vec<SnapshotCandidate> {
        let mut out = Vec::new();
        let fdb = self.data_dir().join("fdb");
        let live = self.path_db(key);
        let Ok(rel) = live.strip_prefix(&fdb) else {
            return out;
        };
        let root = self.data_dir().join("backup");
        let Ok(entries) = fs::read_dir(&root) else {
            return out;
        };
        let mut days: Vec<(String, GoTime)> = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !name.starts_with("fdb-") || name.ends_with(".partial") {
                continue;
            }
            if let Some(t) = gotime::parse_dd_mm_yyyy(&name["fdb-".len()..]) {
                days.push((name, t));
            }
        }
        days.sort_by_key(|d| std::cmp::Reverse(d.1));
        for (name, _) in days {
            let path = root.join(&name).join(rel);
            let mut c = SnapshotCandidate {
                date: name["fdb-".len()..].to_owned(),
                path: path.display().to_string(),
                readable: false,
                records: 0,
                error: String::new(),
            };
            match bucket::read_bucket_file(&path) {
                Ok(b) => {
                    c.readable = true;
                    c.records = b.len();
                }
                Err(e) => c.error = go_bucket_error(&e),
            }
            out.push(c);
        }
        out
    }

    /// `RestoreBucketFromSnapshot`: кладёт бакет из снимка на место живого через
    /// временный файл и переименование (никогда не пишет в живой файл: у него
    /// может быть общий inode со снимком). Пустая `date` — самый новый снимок с
    /// читаемой копией.
    pub fn restore_bucket_from_snapshot(
        &self,
        key: &str,
        date: &str,
    ) -> Result<SnapshotCandidate, String> {
        if key.trim().is_empty() || !key.contains(':') {
            return Err("filedb: key required, format name:originalname".into());
        }
        if self.has_unflushed(key) {
            return Err(format!(
                "filedb: {key} has unflushed changes — run /jsondb/save first, or they would overwrite the restore"
            ));
        }
        let pick = self
            .snapshots_for_key(key)
            .into_iter()
            .find(|c| c.readable && (date.is_empty() || c.date == date));
        let Some(pick) = pick else {
            return Err(if date.is_empty() {
                format!("filedb: no snapshot holds a readable copy of {key}")
            } else {
                format!("filedb: no readable copy of {key} in snapshot {date}")
            });
        };
        let live = self.path_db(key);
        if let Some(dir) = live.parent() {
            fsutil::create_dir_all(dir).map_err(|e| go_path_error("mkdir", dir, &e))?;
        }
        let tmp = fsutil::with_suffix(&live, TMP_SUFFIX);
        let src = Path::new(&pick.path);
        if let Err(e) = fsutil::copy_file_atomic(src, &tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(go_errno_text(&e));
        }
        if let Err(e) = bucket::read_bucket_file(&tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "filedb: restored copy did not read back, live bucket left alone: {}",
                go_bucket_error(&e)
            ));
        }
        // `os.Rename` Go поверх каталога не переименовывает, а отвечает EEXIST.
        let renamed = if fs::symlink_metadata(&live).is_ok_and(|m| m.is_dir()) {
            Err(io::Error::from_raw_os_error(libc_eexist()))
        } else {
            fs::rename(&tmp, &live)
        };
        if let Err(e) = renamed {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "rename {} {}: {}",
                tmp.display(),
                live.display(),
                go_errno_text(&e)
            ));
        }
        self.bucket_changed(key, &live);
        Ok(pick)
    }

    /// `UnreadableKeys`: ключи, бакет которых не читается (то же множество, что
    /// `unreadableBucket` в [`Db::find_corrupt`]). Нет файла — не порча.
    pub fn unreadable_keys(&self) -> Vec<Key> {
        self.sorted_master_keys()
            .into_iter()
            .filter(|k| matches!(self.open_read_no_cache(k), Err(e) if !e.is_not_found()))
            .collect()
    }

    /// `RestoreAllUnreadable`: восстанавливает каждый нечитаемый бакет; неудача с
    /// одним ключом не останавливает остальные.
    pub fn restore_all_unreadable(&self, date: &str) -> Vec<BucketRestoreOutcome> {
        self.unreadable_keys()
            .into_iter()
            .map(|key| match self.restore_bucket_from_snapshot(&key, date) {
                Ok(p) => BucketRestoreOutcome {
                    key: key.to_string(),
                    restored: true,
                    restored_from: p.date,
                    records: p.records,
                    error: String::new(),
                },
                Err(error) => BucketRestoreOutcome {
                    key: key.to_string(),
                    restored: false,
                    restored_from: String::new(),
                    records: 0,
                    error,
                },
            })
            .collect()
    }
}

/// EEXIST («file exists»).
fn libc_eexist() -> i32 {
    17
}

/// `*fs.PathError` Go: `<операция> <путь>: <текст errno>`.
fn go_path_error(op: &str, path: &Path, e: &io::Error) -> String {
    format!("{op} {}: {}", path.display(), go_errno_text(e))
}
