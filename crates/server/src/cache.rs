//! Кэш ответов поиска на 5 минут — `server/cache.go` из jacred-go.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Ключ кэша: префикс и FNV-64a от строки запроса (`cacheKeyFor`). Длина ключа
/// не зависит от длины запроса. Совпадение хэшей у разных запросов отдало бы
/// чужой ответ, как и в Go.
pub fn key_for(prefix: &str, raw_query: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw_query.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{prefix}:{h:016x}")
}

struct Answer {
    data: Vec<u8>,
    created: Instant,
}

/// Отличие от Go: у ответов есть предел по памяти, а протухшие уходят при каждой
/// записи. Go считает только штуки (10 000), а ответ — это сотни килобайт: за
/// сутки разных запросов кэш занимал гигабайты, в которые никто не заглядывал.
pub struct SearchCache {
    entries: Mutex<HashMap<String, Answer>>,
    ttl: Duration,
    max_size: usize,
    max_bytes: usize,
}

impl SearchCache {
    pub fn new(ttl: Duration, max_size: usize, max_bytes: usize) -> SearchCache {
        SearchCache {
            entries: Mutex::new(HashMap::new()),
            ttl,
            max_size,
            max_bytes,
        }
    }

    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let answer = entries.get(key)?;
        if answer.created.elapsed() > self.ttl {
            entries.remove(key);
            return None;
        }
        Some(answer.data.clone())
    }

    /// Не помещается — уходят самые старые, сразу с запасом в десятую часть.
    pub fn set(&self, key: String, data: Vec<u8>) {
        if data.len() > self.max_bytes {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.remove(&key);
        entries.retain(|_, a| a.created.elapsed() <= self.ttl);
        let mut bytes = data.len() + entries.values().map(|a| a.data.len()).sum::<usize>();
        if entries.len() >= self.max_size || bytes > self.max_bytes {
            let mut oldest: Vec<_> = entries
                .iter()
                .map(|(k, a)| (a.created, k.clone()))
                .collect();
            oldest.sort_unstable();
            for (_, k) in oldest {
                if entries.len() < self.max_size - self.max_size / 10
                    && bytes <= self.max_bytes - self.max_bytes / 10
                {
                    break;
                }
                bytes -= entries.remove(&k).map_or(0, |a| a.data.len());
            }
        }
        let created = Instant::now();
        entries.insert(key, Answer { data, created });
    }

    pub fn invalidate(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn kept(c: &SearchCache) -> Vec<String> {
        let mut keys: Vec<String> = c.entries.lock().unwrap().keys().cloned().collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn fnv_matches_go() {
        // hash/fnv New64a("") и ("a").
        assert_eq!(key_for("p", ""), "p:cbf29ce484222325");
        assert_eq!(key_for("p", "a"), "p:af63dc4c8601ec8c");
    }

    #[test]
    fn the_oldest_answers_go_when_there_are_too_many() {
        let c = SearchCache::new(MINUTE, 10, 1000);
        for i in 10..20 {
            c.set(i.to_string(), vec![]);
        }
        assert_eq!(kept(&c).len(), 10);
        c.set("20".into(), vec![]);
        assert_eq!(
            kept(&c),
            (12..=20).map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn answers_are_limited_by_memory() {
        let c = SearchCache::new(MINUTE, 100, 1000);
        for i in 0..10 {
            c.set(i.to_string(), vec![0; 100]);
        }
        // Ровно предел: ещё ничего не ушло.
        assert_eq!(kept(&c).len(), 10);
        c.set("a".into(), vec![0; 100]);
        assert_eq!(kept(&c), ["2", "3", "4", "5", "6", "7", "8", "9", "a"]);
        // Тот же запрос снова: прежний ответ места не занимает.
        c.set("a".into(), vec![0; 200]);
        assert_eq!(kept(&c).len(), 9);
        assert_eq!(c.get("a").unwrap().len(), 200);
        // Больше всего предела — не хранится и других не вытесняет.
        c.set("b".into(), vec![0; 1001]);
        assert_eq!(kept(&c).len(), 9);
        c.set("c".into(), vec![0; 1000]);
        assert_eq!(kept(&c), ["c"]);
    }

    #[test]
    fn expired_answers_do_not_wait_for_their_query() {
        let c = SearchCache::new(MINUTE, 100, 1000);
        c.set("old".into(), vec![1]);
        c.set("fresh".into(), vec![2]);
        let long_ago = Instant::now().checked_sub(MINUTE * 2).unwrap();
        c.entries.lock().unwrap().get_mut("old").unwrap().created = long_ago;
        c.set("new".into(), vec![3]);
        assert_eq!(kept(&c), ["fresh", "new"]);
        c.entries.lock().unwrap().get_mut("fresh").unwrap().created = long_ago;
        assert_eq!(c.get("fresh"), None);
        assert_eq!(kept(&c), ["new"]);
        c.invalidate();
        assert_eq!(c.get("new"), None);
    }
}
