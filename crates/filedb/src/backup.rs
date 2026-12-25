//! Ежедневные резервные копии после записи индекса (`dailyBackup`,
//! `dailyDataSnapshot`, `pruneDataSnapshots`):
//!
//! - `Data/masterDb_ДД-ММ-ГГГГ.bz` — копия индекса, хранятся 3 дня;
//! - `Data/backup/fdb-ДД-ММ-ГГГГ/` — снимок `Data/fdb` на жёстких ссылках
//!   вместе с `masterDb.bz`, хранятся 3 дня.
//!
//! Снимок на жёстких ссылках остаётся снимком только потому, что бакет никогда
//! не переписывается на месте: запись создаёт новый файл и переименовывает его
//! поверх, а старый inode живёт, пока на него ссылается снимок. Запись в живой
//! файл испортила бы все снимки сразу.

use std::fs;
use std::path::Path;

use crate::bucket::TMP_SUFFIX;
use crate::fsutil::{self, WalkErrors};
use crate::gotime;

/// Сколько дней хранить копии индекса и снимки.
const KEEP_DAYS: i64 = 3;

pub(crate) fn daily_backup(data_dir: &Path, master_path: &Path) {
    let dir = master_path.parent().unwrap_or(data_dir);
    let today = gotime::local_date_today();
    let backup_path = dir.join(format!("masterDb_{today}.bz"));
    if fs::metadata(&backup_path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        && let Err(e) = fsutil::copy_file_atomic(master_path, &backup_path)
    {
        tracing::warn!("filedb: masterDb backup failed: {e}");
    }

    daily_data_snapshot(data_dir);

    let cutoff = gotime::local_days_ago(KEEP_DAYS);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == "masterDb.bz" {
            continue;
        }
        let Some(date) = name
            .strip_prefix("masterDb_")
            .and_then(|n| n.strip_suffix(".bz"))
        else {
            continue;
        };
        if gotime::parse_dd_mm_yyyy(date).is_some_and(|t| t < cutoff) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Снимок `Data/fdb` в `Data/backup/fdb-ДД-ММ-ГГГГ`, раз в день. Собирается в
/// `<имя>.partial` и переименовывается целиком, чтобы недостроенный снимок
/// нельзя было принять за готовый.
pub(crate) fn daily_data_snapshot(data_dir: &Path) {
    let fdb = data_dir.join("fdb");
    if !fdb.is_dir() {
        return;
    }
    let root = data_dir.join("backup");
    let today = gotime::local_date_today();
    let final_dir = root.join(format!("fdb-{today}"));
    if fs::metadata(&final_dir).is_ok() {
        prune_data_snapshots(&root);
        return;
    }
    let staging = fsutil::with_suffix(&final_dir, ".partial");
    let _ = fs::remove_dir_all(&staging);
    if let Err(e) = fsutil::create_dir_all(&staging) {
        tracing::warn!("filedb: data snapshot failed: {e}");
        return;
    }

    let (mut linked, mut failed) = (0usize, 0usize);
    let _ = fsutil::walk_files(&fdb, WalkErrors::Skip, &mut |path| {
        if path
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(TMP_SUFFIX.as_bytes())
        {
            return;
        }
        let Ok(rel) = path.strip_prefix(&fdb) else {
            return;
        };
        let dst = staging.join(rel);
        let ok = dst
            .parent()
            .is_none_or(|p| fsutil::create_dir_all(p).is_ok())
            && fs::hard_link(path, &dst).is_ok();
        if ok {
            linked += 1;
        } else {
            failed += 1;
        }
    });
    if linked == 0 {
        let _ = fs::remove_dir_all(&staging);
        // Пустой Data/fdb — обычное состояние свежей установки, о нём не пишем.
        if failed > 0 {
            tracing::warn!(
                "filedb: data snapshot produced nothing (linked={linked} failed={failed})"
            );
        }
        return;
    }
    // Индекс рядом с данными, чтобы восстановление из снимка было самодостаточным.
    let master = data_dir.join("masterDb.bz");
    if master.exists() {
        let dst = staging.join("masterDb.bz");
        if fs::hard_link(&master, &dst).is_err() {
            let _ = fsutil::copy_file_atomic(&master, &dst);
        }
    }
    if let Err(e) = fs::rename(&staging, &final_dir) {
        let _ = fs::remove_dir_all(&staging);
        tracing::warn!("filedb: data snapshot could not be published: {e}");
        return;
    }
    if failed > 0 {
        tracing::warn!(
            "filedb: data snapshot {today} — {linked} buckets linked, {failed} could not be (is Data/backup on another filesystem?)"
        );
    } else {
        tracing::info!("filedb: data snapshot {today} — {linked} buckets");
    }
    prune_data_snapshots(&root);
}

/// Удаляет снимки старше трёх дней и любые `.partial`, оставшиеся от прерванных прогонов.
fn prune_data_snapshots(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let cutoff = gotime::local_days_ago(KEEP_DAYS);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("fdb-") else {
            continue;
        };
        if name.ends_with(".partial") || gotime::parse_dd_mm_yyyy(rest).is_some_and(|t| t < cutoff)
        {
            let path = entry.path();
            if fs::remove_dir_all(&path).is_err() {
                let _ = fs::remove_file(&path);
            }
        }
    }
}
