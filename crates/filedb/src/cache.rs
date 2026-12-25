//! Кэш прочитанных бакетов (`evercache` в `init.yaml`). Порт `filedb/evercache.go`
//! с одним отличием: кэш не может запомнить старую версию бакета.
//!
//! В Go читатель, который начал читать файл до сохранения бакета, а закончил
//! после, кладёт в кэш уже устаревшее содержимое, и кэш отдаёт его дальше
//! (запись продлевается при каждом чтении). Здесь каждое сохранение увеличивает
//! «эпоху» кэша, и чтение с диска попадает в кэш, только если эпоха за время
//! чтения не менялась. Сохранение и проверка идут под одним замком, поэтому
//! устаревшая версия либо не попадёт в кэш, либо будет из него сразу удалена.
//!
//! Второе отличие — предел по числу записей ([`MAX_RECORDS`]). У Go предел только по
//! числу бакетов, а бакеты бывают очень разные: обычный — одна раздача, «NHL» на
//! проде — 20 тысяч, это 60 МБ в памяти.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::lock;
use crate::value::Bucket;

/// Записей во всех бакетах кэша вместе — около 60 МБ.
const MAX_RECORDS: usize = 20_000;
/// Бакет больше этого в кэш не идёт: он вытеснил бы сотни обычных.
const MAX_BUCKET: usize = MAX_RECORDS / 4;

#[derive(Default)]
pub(crate) struct BucketCache {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<PathBuf, Entry>,
    /// Записей во всех бакетах `entries`.
    records: usize,
    epoch: u64,
}

impl Inner {
    fn insert(&mut self, path: &Path, bucket: Arc<Bucket>) {
        self.remove(path);
        self.records += bucket.len();
        let accessed = Instant::now();
        self.entries
            .insert(path.to_owned(), Entry { bucket, accessed });
    }

    fn remove(&mut self, path: &Path) {
        if let Some(e) = self.entries.remove(path) {
            self.records -= e.bucket.len();
        }
    }

    /// Выбрасывает самые давние: не меньше `take` и пока записей больше предела.
    fn evict_oldest(&mut self, take: usize) {
        let mut by_age: Vec<(Instant, PathBuf)> = self
            .entries
            .iter()
            .map(|(p, e)| (e.accessed, p.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(t, _)| *t);
        for (n, (_, p)) in by_age.iter().enumerate() {
            if n >= take && self.records <= MAX_RECORDS {
                break;
            }
            self.remove(p);
        }
    }
}

struct Entry {
    bucket: Arc<Bucket>,
    accessed: Instant,
}

impl BucketCache {
    /// Текущая эпоха; брать до того, как проверять несохранённые бакеты.
    pub fn epoch(&self) -> u64 {
        lock(&self.inner).epoch
    }

    /// Бакет из кэша, если к нему обращались не раньше `ttl` назад (`ecGet`).
    pub fn get(&self, path: &Path, ttl: Duration) -> Option<Arc<Bucket>> {
        let mut inner = lock(&self.inner);
        let entry = inner.entries.get_mut(path)?;
        let now = Instant::now();
        if now.saturating_duration_since(entry.accessed) > ttl {
            return None;
        }
        entry.accessed = now;
        Some(Arc::clone(&entry.bucket))
    }

    /// Кладёт прочитанный с диска бакет, если с `epoch` ничего не сохранялось
    /// (`ecPut`). При переполнении сверх `max` выбрасывает `take` самых давних,
    /// сверх [`MAX_RECORDS`] — сколько нужно.
    pub fn put_if_unchanged(
        &self,
        path: &Path,
        bucket: Arc<Bucket>,
        epoch: u64,
        max: i64,
        take: i64,
    ) {
        let mut inner = lock(&self.inner);
        if inner.epoch != epoch || bucket.len() > MAX_BUCKET {
            return;
        }
        inner.insert(path, bucket);
        if max > 0 && inner.entries.len() as i64 > max {
            inner.evict_oldest(if take <= 0 { 200 } else { take as usize });
        } else if inner.records > MAX_RECORDS {
            inner.evict_oldest(0);
        }
    }

    /// Убирает бакет из кэша и сдвигает эпоху (`ecDelete`); вызывается при
    /// каждом сохранении бакета.
    pub fn invalidate(&self, path: &Path) {
        let mut inner = lock(&self.inner);
        inner.remove(path);
        inner.epoch += 1;
    }

    /// Убирает до `take` записей, к которым не обращались дольше `ttl`
    /// (`take <= 0` — все такие). Возвращает число убранных (`EvictCache`).
    pub fn evict_stale(&self, ttl: Duration, take: i64) -> usize {
        let mut inner = lock(&self.inner);
        let now = Instant::now();
        let stale: Vec<PathBuf> = inner
            .entries
            .iter()
            .filter(|(_, e)| now.saturating_duration_since(e.accessed) > ttl)
            .map(|(p, _)| p.clone())
            .take(if take > 0 { take as usize } else { usize::MAX })
            .collect();
        for p in &stale {
            inner.remove(p);
        }
        stale.len()
    }

    pub fn len(&self) -> usize {
        lock(&self.inner).entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn bucket(records: usize) -> Arc<Bucket> {
        Arc::new((0..records).map(|n| (format!("{n:05}"), None)).collect())
    }

    /// Предел — по записям, а не только по бакетам: уходят самые давние, а бакет
    /// величиной с четверть кэша в него не попадает.
    #[test]
    fn the_cache_is_limited_by_records() {
        let cache = BucketCache::default();
        let put = |name: &str, records| {
            cache.put_if_unchanged(Path::new(name), bucket(records), cache.epoch(), 300, 100);
        };
        let has = |name: &str| cache.get(Path::new(name), HOUR).is_some();
        put("big", MAX_BUCKET + 1);
        assert!(!has("big"));
        for name in ["1", "2", "3", "4"] {
            put(name, MAX_BUCKET);
        }
        assert_eq!(cache.len(), 4);
        assert!(has("1"));
        put("5", 1);
        assert_eq!(
            ["1", "2", "3", "4", "5"].map(has),
            [true, false, true, true, true]
        );

        // Счёт записей сходится после замены, удаления и устаревания.
        let records = || lock(&cache.inner).records;
        assert_eq!(records(), 3 * MAX_BUCKET + 1);
        put("5", 7);
        assert_eq!(records(), 3 * MAX_BUCKET + 7);
        cache.invalidate(Path::new("1"));
        cache.invalidate(Path::new("нет такого"));
        assert_eq!(records(), 2 * MAX_BUCKET + 7);
        assert_eq!(cache.evict_stale(Duration::ZERO, 0), 3);
        assert_eq!(records(), 0);
        // Ровно предел — ещё не лишнее.
        put("1", 1);
        for name in ["2", "3", "4", "5"] {
            put(name, MAX_BUCKET);
        }
        assert_eq!(records(), MAX_RECORDS);
    }

    /// Сверх числа бакетов уходят сразу `take` самых давних, как в Go.
    #[test]
    fn the_cache_is_limited_by_buckets() {
        let cache = BucketCache::default();
        for n in 0..6 {
            let path = PathBuf::from(n.to_string());
            cache.put_if_unchanged(&path, bucket(1), cache.epoch(), 5, 3);
        }
        let left = ["0", "1", "2", "3", "4", "5"].map(|n| cache.get(Path::new(n), HOUR).is_some());
        assert_eq!(left, [false, false, false, true, true, true]);
    }
}
