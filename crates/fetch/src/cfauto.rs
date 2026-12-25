//! Реестр автоопределения Cloudflare (`core/cf_auto.go`), `Data/temp/cf_auto.json`.
//!
//! Домен, который на обычный запрос ответил челленджем, дальше идёт через
//! браузер независимо от `fetchmode`. Файл — `{"домен": unix-секунды}`; запись
//! откладывается на 5 с, чтобы сотня отметок за обход стала одной записью.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const FLUSH_DELAY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Inner {
    map: HashMap<String, SystemTime>,
    dirty: bool,
    flush_pending: bool,
}

pub struct CfAuto {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

impl CfAuto {
    /// Реестр с файлом `path` (`None` — только в памяти). Записи старше 30 дней
    /// при загрузке отбрасываются.
    pub fn open(path: Option<PathBuf>) -> Arc<CfAuto> {
        let mut inner = Inner::default();
        if let Some(raw) = path.as_ref().and_then(|p| std::fs::read(p).ok())
            && let Ok(map) = serde_json::from_slice::<HashMap<String, i64>>(&raw)
        {
            let now = SystemTime::now();
            for (domain, ts) in map {
                let t = from_unix(ts);
                if now.duration_since(t).unwrap_or_default() <= TTL {
                    inner.map.insert(domain, t);
                }
            }
            if !inner.map.is_empty() {
                tracing::info!(
                    "cf-auto: loaded {} previously detected CF domain(s)",
                    inner.map.len()
                );
            }
        }
        Arc::new(CfAuto {
            path,
            inner: Mutex::new(inner),
        })
    }

    /// `markDomainCF`: домен отдаёт челлендж; повторная отметка продлевает срок.
    pub fn mark(self: &Arc<Self>, domain: &str) {
        if domain.is_empty() {
            return;
        }
        let existed = {
            let mut g = self.inner.lock().unwrap();
            let existed = g
                .map
                .insert(domain.to_string(), SystemTime::now())
                .is_some();
            self.mark_dirty(&mut g);
            existed
        };
        if !existed {
            tracing::info!(
                "cf-auto: detected CloudFlare on {domain} — future requests will use flaresolverr"
            );
        }
    }

    /// `isDomainCFAuto`.
    pub fn is_cf(&self, domain: &str) -> bool {
        if domain.is_empty() {
            return false;
        }
        let g = self.inner.lock().unwrap();
        g.map
            .get(domain)
            .is_some_and(|t| t.elapsed().unwrap_or_default() < TTL)
    }

    /// `CFAutoSnapshot`: домен → когда последний раз видели челлендж.
    pub fn snapshot(&self) -> BTreeMap<String, SystemTime> {
        let g = self.inner.lock().unwrap();
        g.map.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    /// `ClearCFAuto`: убрать домен (пустой — все); сколько записей убрано.
    pub fn clear(self: &Arc<Self>, domain: &str) -> usize {
        let mut g = self.inner.lock().unwrap();
        let n = if domain.is_empty() {
            std::mem::take(&mut g.map).len()
        } else if g.map.remove(domain).is_some() {
            1
        } else {
            return 0;
        };
        self.mark_dirty(&mut g);
        n
    }

    /// `FlushCFAuto`: записать сейчас (при остановке).
    pub fn flush(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.dirty {
            g.dirty = false;
            self.save(&g);
        }
    }

    fn mark_dirty(self: &Arc<Self>, g: &mut Inner) {
        if self.path.is_none() {
            return;
        }
        g.dirty = true;
        if g.flush_pending {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                g.flush_pending = true;
                let me = Arc::clone(self);
                rt.spawn(async move {
                    tokio::time::sleep(FLUSH_DELAY).await;
                    me.inner.lock().unwrap().flush_pending = false;
                    me.flush();
                });
            }
            Err(_) => {
                g.dirty = false;
                self.save(g);
            }
        }
    }

    fn save(&self, g: &Inner) {
        let Some(path) = &self.path else { return };
        let out: BTreeMap<&str, i64> = g
            .map
            .iter()
            .map(|(k, v)| (k.as_str(), to_unix(*v)))
            .collect();
        let body = serde_json::to_vec(&out).expect("карта строк и чисел");
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, body) {
            tracing::warn!("cf-auto: write {}: {e}", path.display());
            return;
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            tracing::warn!("cf-auto: rename {}: {e}", path.display());
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

pub(crate) fn to_unix(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs_f64().ceil() as i64),
    }
}

pub(crate) fn from_unix(ts: i64) -> SystemTime {
    if ts >= 0 {
        UNIX_EPOCH + Duration::from_secs(ts as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(ts.unsigned_abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cf_auto.json");
        let old = to_unix(SystemTime::now()) - 31 * 24 * 3600;
        std::fs::write(
            &path,
            format!(
                r#"{{"old.org":{old},"x.org":{}}}"#,
                to_unix(SystemTime::now())
            ),
        )
        .unwrap();
        let reg = CfAuto::open(Some(path.clone()));
        assert!(reg.is_cf("x.org"));
        assert!(
            !reg.is_cf("old.org"),
            "запись старше 30 дней должна отпасть"
        );
        reg.mark("b.org");
        reg.flush();
        let saved: BTreeMap<String, i64> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved.keys().cloned().collect::<Vec<_>>(),
            ["b.org", "x.org"]
        );
        assert_eq!(reg.clear(""), 2);
        assert_eq!(reg.clear("nope"), 0);
        reg.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
    }
}
