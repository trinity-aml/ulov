//! Лента новых раздач для Torznab: запрос без текста и идентификатора. У Go и
//! C# такая лента всегда пуста.
//!
//! Порядок — по `updateTime`: когда раздачу узнал или обновил Ulov. Не по
//! `createTime`: у многих трекеров это дата без времени, а клиент читает ленту до
//! последней раздачи, которую уже видел, и новинка с датой «сегодня, 00:00»
//! осталась бы за ней.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::*;

/// Сколько бакетов читается ради одной ленты. Обычно хватает нескольких сотен:
/// новые бакеты идут первыми. Предел нужен, когда время в индексе новее самих
/// раздач (база, только что пришедшая из `/sync`) или подходящих раздач мало.
const MAX_BUCKETS: usize = 3000;

impl Db {
    /// До `want` раздач с magnet, новые первыми. Дубли разных трекеров слиты, как
    /// в поиске, и считаются за одну. `keep` — отбор клиента.
    pub fn latest(
        &self,
        want: usize,
        api_key: &str,
        keep: impl Fn(&Torrent) -> bool,
    ) -> Vec<Torrent> {
        let mut found = Collected::default();
        // Время `want` самых новых раздач из прочитанных, старейшая — сверху.
        let mut newest = BinaryHeap::new();
        let mut hashes = HashSet::new();
        for entry in self.rebuild_ordered_cache().iter().rev().take(MAX_BUCKETS) {
            // Раздача не новее своего бакета: дальше ни одна в ленту не попадёт.
            if newest.len() >= want
                && newest
                    .peek()
                    .is_none_or(|Reverse(t)| *t >= entry.value.update_time)
            {
                break;
            }
            for t in self.records(&entry.key) {
                if jackett_skip(&t)
                    || !self.tracker_allowed(&as_string(t.get("trackerName")))
                    || !allowed_for_key(&t, api_key)
                    || !keep(&t)
                {
                    continue;
                }
                let (hex, ..) = parse_magnet(&as_string(t.get("magnet")));
                if hex.is_empty() {
                    continue;
                }
                if hashes.insert(hex) {
                    newest.push(Reverse(torrent_time(&t, "updateTime")));
                    if newest.len() > want {
                        newest.pop();
                    }
                }
                found.add(self, t);
            }
        }
        let mut items: Vec<(GoTime, String, Torrent)> = found
            .0
            .into_iter()
            .map(|(url, t)| (torrent_time(&t, "updateTime"), url, t))
            .collect();
        items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut items: Vec<Torrent> = items.into_iter().map(|(_, _, t)| t).collect();
        if self.config().merge_duplicates {
            items = merge_duplicate_magnets(items);
        }
        items.truncate(want);
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gotime::parse_rfc3339_strict;
    use crate::{Bucket, name_to_hash};
    use serde_json::json;

    fn at(minute: u32) -> GoTime {
        parse_rfc3339_strict(&format!("2024-05-01T10:{minute:02}:00Z")).unwrap()
    }

    /// Бакет `name` со временем `bucket` и раздачами: минута обновления, цифра хеша.
    fn put(db: &Db, name: &str, bucket: u32, rows: &[(u32, &str)]) {
        let rows: Bucket = rows
            .iter()
            .map(|(minute, hash)| {
                let url = format!("http://rutor.test/{name}{minute}");
                let Value::Object(t) = json!({
                    "trackerName": "rutor", "url": url, "title": name, "name": name,
                    "originalname": name, "types": ["movie"],
                    "magnet": format!("magnet:?xt=urn:btih:{}", hash.repeat(40)),
                    "createTime": "2024-01-01T00:00:00Z",
                    "updateTime": format!("2024-05-01T10:{minute:02}:00Z"),
                }) else {
                    unreachable!()
                };
                (url, Some(t.into()))
            })
            .collect();
        db.save_bucket(&name_to_hash(name, name), rows, at(bucket));
    }

    fn latest(db: &Db, want: usize) -> String {
        let ids: Vec<String> = db
            .latest(want, "", |_| true)
            .iter()
            .map(|t| as_string(t.get("url")).rsplit('/').next().unwrap().into())
            .collect();
        ids.join(" ")
    }

    /// Лишние бакеты не читаются: лента из одной раздачи — это один бакет, а не
    /// вся база. Бакет с тем же временем уже не нужен.
    #[test]
    fn reads_no_more_buckets_than_needed() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::new(ulov_config::Config::default(), tmp.path());
        put(&db, "one", 1, &[(1, "a")]);
        put(&db, "two", 2, &[(2, "b")]);
        put(&db, "three", 3, &[(3, "c")]);
        put(&db, "three2", 3, &[(3, "d")]);
        // Старая раздача в новом бакете чтения не продлевает.
        put(&db, "four", 4, &[(4, "e"), (1, "f")]);
        for (want, reads) in [(1, 2), (2, 3), (3, 4), (4, 5), (5, 5), (6, 6), (7, 6)] {
            let read = std::cell::Cell::new(0);
            let got = db.latest(want, "", |_| {
                read.set(read.get() + 1);
                true
            });
            assert_eq!((got.len(), read.get()), (want.min(6), reads), "{want}");
        }
    }

    /// Время бакета бывает новее его раздач, поэтому чтение кончается, только
    /// когда оставшиеся бакеты заведомо старше всего найденного.
    #[test]
    fn reads_until_the_rest_is_older() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = ulov_config::Config {
            merge_duplicates: true,
            ..Default::default()
        };
        let db = Db::new(cfg, tmp.path());
        put(&db, "touched", 30, &[(1, "a"), (2, "b")]);
        put(&db, "fresh", 20, &[(20, "c"), (3, "d")]);
        put(&db, "middle", 10, &[(10, "e")]);
        // Дубль новой раздачи места в ленте не занимает.
        put(&db, "double", 9, &[(9, "c")]);
        put(&db, "old", 5, &[(5, "f")]);
        assert_eq!(latest(&db, 1), "fresh20");
        assert_eq!(latest(&db, 2), "fresh20 middle10");
        assert_eq!(latest(&db, 3), "fresh20 middle10 old5");
        assert_eq!(latest(&db, 4), "fresh20 middle10 old5 fresh3");
        assert_eq!(
            latest(&db, 100),
            "fresh20 middle10 old5 fresh3 touched2 touched1"
        );
        assert_eq!(latest(&db, 0), "");
        // Новая раздача видна сразу, хотя порядок индекса кэшируется.
        put(&db, "newest", 40, &[(40, "9")]);
        assert_eq!(latest(&db, 2), "newest40 fresh20");
    }
}
