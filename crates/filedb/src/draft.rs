//! Черновик бакета для парсеров.
//!
//! Парсер читает бакет, качает magnet и страницы раздач (секунды и минуты), и
//! только потом сохраняет. Другой парсер за это время мог записать в тот же
//! бакет своё: одно и то же аниме есть на нескольких трекерах, а cron запускает
//! их в одну минуту. Go сохраняет свою копию целиком, и чужая запись пропадает.
//! Осознанное отличие: [`Db::save_draft`] переносит в бакет только то, что
//! поменял сам парсер.

use std::collections::BTreeSet;
use std::ops::{Deref, DerefMut};

use crate::Db;
use crate::bucket::BucketError;
use crate::gotime::GoTime;
use crate::value::Bucket;

/// Бакет, каким его прочитал и поправил парсер, и то, каким он был при чтении.
#[derive(Default)]
pub struct Draft {
    base: Bucket,
    bucket: Bucket,
    /// Счётчик изменений базы перед чтением `base`.
    changes: Option<u64>,
}

impl Deref for Draft {
    type Target = Bucket;

    fn deref(&self) -> &Bucket {
        &self.bucket
    }
}

impl DerefMut for Draft {
    fn deref_mut(&mut self) -> &mut Bucket {
        &mut self.bucket
    }
}

impl Db {
    /// [`Db::open_read_or_empty`] для парсера, который сохранит бакет позже.
    pub fn open_draft(&self, key: &str) -> Result<Draft, BucketError> {
        let changes = Some(self.changes_of(key));
        let base = self.open_read_or_empty(key)?;
        Ok(Draft {
            bucket: base.clone(),
            base,
            changes,
        })
    }

    /// [`Db::save_bucket`] поверх того, что в бакете сейчас: записи, которые
    /// парсер не трогал, остаются какими их оставили другие. Одну и ту же запись
    /// поменяли оба — остаётся последняя.
    pub fn save_draft(&self, key: &str, draft: Draft, updated_at: GoTime) {
        let Draft {
            base,
            mut bucket,
            changes,
        } = draft;
        let mine: BTreeSet<String> = bucket
            .keys()
            .chain(base.keys())
            .filter(|url| base.get(*url) != bucket.get(*url))
            .cloned()
            .collect();
        self.prepare_bucket_details(&mut bucket);
        let _guard = self.lock_key(key);
        // Бакет никто не менял — перечитывать нечего: «NHL» на проде — 60 МБ.
        let current = if changes == Some(self.changes_of(key)) {
            None
        } else {
            match self.open_read(key) {
                Ok(b) => Some(b),
                Err(e) if e.is_not_found() => Some(Bucket::new()),
                // Прочитать нечего — остаётся то, что прочитал парсер.
                Err(_) => None,
            }
        };
        if let Some(current) = current.filter(|c| *c != base) {
            bucket.retain(|url, _| mine.contains(url) || current.contains_key(url));
            for (url, t) in current {
                if !mine.contains(&url) && base.get(&url) != Some(&t) {
                    bucket.insert(url, t);
                }
            }
        }
        self.save_bucket_internal(key, bucket, updated_at);
    }
}

#[cfg(test)]
#[path = "draft_tests.rs"]
mod tests;
