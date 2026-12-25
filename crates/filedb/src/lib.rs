//! Файловая база раздач в каталоге `Data/` — порт пакета `filedb` из jacred-go.
//!
//! Формат на диске тот же, что у Go, и каталог можно переключать между
//! сборками в обе стороны:
//!
//! - `Data/fdb/<2>/<30>` — бакеты: gzip с JSON `{url раздачи: запись}`; имя файла —
//!   MD5 ключа бакета `имя:оригинальное_имя` ([`name_to_hash`], [`bucket_path`]);
//! - `Data/masterDb.bz` — индекс: gzip с JSON `{ключ: {updateTime, fileTime}}`;
//! - `Data/masterDb_ДД-ММ-ГГГГ.bz`, `Data/backup/fdb-ДД-ММ-ГГГГ/` — резервные копии.
//!
//! Записи бакета хранятся как JSON-объекты ([`Torrent`]), а не структура: так
//! сохраняются поля, о которых этот код не знает.

mod backup;
mod bucket;
mod cache;
mod db;
mod draft;
mod fdblog;
mod fsutil;
mod fulldetails;
pub mod gojson;
pub mod gostr;
pub mod gotime;
pub mod gourl;
mod index;
mod keys;
mod maintenance;
mod merge;
mod search;
pub mod seasonfilter;
pub mod tracks;
mod value;
mod voicematch;
mod voices;

use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub use bucket::BucketError;
pub use db::{Db, KeyGuard, MasterEntry};
pub use draft::Draft;
pub use fdblog::FdbLog;
pub use fulldetails::{compute_seasons, compute_size, recompute_voices, update_full_details};
pub use gotime::GoTime;
pub use index::Key;
pub use index::TorrentInfo;
pub use keys::{bucket_path, md5_hex, name_to_hash, search_name};
pub use maintenance::{BucketRestoreOutcome, SnapshotCandidate, go_bucket_error, go_errno_text};
pub use merge::{MergeResult, find_by_tracker_id, merge_torrent, torrent_id_from_url};
pub use search::{
    IdTitles, JackettResult, QualityRow, Qualitys, SearchParams, TitleKind, TorrentsParams,
};
pub use value::{
    Bucket, Torrent, as_float, as_int, as_string, as_string_slice, go_float_to_int, torrent_key,
    torrent_time, torrent_time_zoned,
};

// Паника в другом потоке не делает данные под замком негодными: всё, что под
// ними меняется, меняется целиком. Поэтому «отравление» замка не распространяем.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn read<T>(l: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn write<T>(l: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(PoisonError::into_inner)
}
