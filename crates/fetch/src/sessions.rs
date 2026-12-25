//! Куки по доменам в `Data/cookie/<домен>.json` (`core/sessionstore.go`).
//!
//! В одном файле и кука входа (её пишут парсеры), и сессия браузера —
//! куки и User-Agent, полученные при обходе Cloudflare. Изменения копятся в
//! памяти и пишутся на диск через 5 с одной пачкой.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::cfauto::{from_unix, to_unix};

const FLUSH_DELAY: Duration = Duration::from_secs(5);

/// Файл домена. Порядок полей и `omitempty` — как в Go.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct DomainSession {
    domain: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    auth_cookie: String,
    #[serde(skip_serializing_if = "is_zero")]
    auth_saved_at: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    flare_cookie: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    flare_user_agent: String,
    #[serde(skip_serializing_if = "is_zero")]
    flare_obtained: i64,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

/// Сессия браузера для домена: куки, User-Agent, с которым они получены, и когда.
#[derive(Clone)]
pub struct FlareSession {
    pub cookies: String,
    pub user_agent: String,
    pub browser_id: String,
    pub obtained: SystemTime,
}

impl std::fmt::Debug for FlareSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlareSession")
            .field("cookies", &crate::cookies::cookie_names(&[&self.cookies]))
            .field("user_agent", &self.user_agent)
            .field("obtained", &self.obtained)
            .finish()
    }
}

#[derive(Default)]
struct Inner {
    /// `None` — файла нет (или он испорчен и будет перезаписан).
    cache: HashMap<String, Option<DomainSession>>,
    dirty: HashSet<String>,
    flush_pending: bool,
}

pub struct SessionStore {
    dir: PathBuf,
    inner: Mutex<Inner>,
}

/// `DomainFromHost`: хост из значения `host` конфига — без схемы, пути и порта,
/// в нижнем регистре.
pub fn domain_from_host(host: &str) -> String {
    let host = host.trim();
    if host.is_empty() {
        return String::new();
    }
    let with_scheme = if host.contains("://") {
        host.to_string()
    } else {
        format!("https://{host}")
    };
    match url::Url::parse(&with_scheme) {
        Ok(u) if u.host_str().is_some_and(|h| !h.is_empty()) => u
            .host_str()
            .unwrap()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_lowercase(),
        _ => host.trim_matches('/').to_lowercase(),
    }
}

impl SessionStore {
    pub fn open(dir: impl Into<PathBuf>) -> Arc<SessionStore> {
        let dir = dir.into();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!("session-store: mkdir {}: {e}", dir.display());
        }
        Arc::new(SessionStore {
            dir,
            inner: Mutex::new(Inner::default()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, domain: &str) -> PathBuf {
        let safe = domain.replace(['/', '\\'], "_").replace("..", "_");
        self.dir.join(format!("{safe}.json"))
    }

    /// Сессия домена из кэша; при первом обращении читается файл.
    fn load<'a>(&self, g: &'a mut Inner, domain: &str) -> Option<&'a mut DomainSession> {
        if !g.cache.contains_key(domain) {
            let loaded = match std::fs::read(self.path(domain)) {
                Ok(raw) => match serde_json::from_slice::<DomainSession>(&raw) {
                    Ok(mut d) => {
                        if d.domain.is_empty() {
                            d.domain = domain.to_string();
                        }
                        Some(d)
                    }
                    // Испорченный файл не перечитывается; первое же сохранение его перезапишет.
                    Err(_) => None,
                },
                Err(_) => None,
            };
            g.cache.insert(domain.to_string(), loaded);
        }
        g.cache.get_mut(domain).and_then(Option::as_mut)
    }

    fn store(self: &Arc<Self>, g: &mut Inner, d: DomainSession) {
        let domain = d.domain.clone();
        let keep = !d.auth_cookie.is_empty() || !d.flare_cookie.is_empty();
        g.cache.insert(domain.clone(), keep.then_some(d));
        g.dirty.insert(domain);
        if g.flush_pending {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                g.flush_pending = true;
                let me = Arc::clone(self);
                rt.spawn(async move {
                    tokio::time::sleep(FLUSH_DELAY).await;
                    me.flush();
                });
            }
            Err(_) => self.write_dirty(g),
        }
    }

    /// Записать всё отложенное сейчас (при остановке).
    pub fn flush(&self) {
        let mut g = self.inner.lock().unwrap();
        g.flush_pending = false;
        self.write_dirty(&mut g);
    }

    fn write_dirty(&self, g: &mut Inner) {
        if g.dirty.is_empty() {
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&self.dir) {
            tracing::warn!("session-store: mkdir {}: {e}", self.dir.display());
            return;
        }
        for domain in std::mem::take(&mut g.dirty) {
            let path = self.path(&domain);
            let Some(Some(d)) = g.cache.get(&domain) else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            let body = serde_json::to_vec(d).expect("строки и числа");
            if let Err(e) = write_private(&path, &body) {
                tracing::warn!("session-store: write {}: {e}", path.display());
            }
        }
    }

    /// `LoadAuth`: кука входа и когда её сохранили (`None`, если неизвестно).
    pub fn load_auth(&self, domain: &str) -> (String, Option<SystemTime>) {
        if domain.is_empty() {
            return (String::new(), None);
        }
        let mut g = self.inner.lock().unwrap();
        match self.load(&mut g, domain) {
            Some(d) if d.auth_saved_at != 0 => {
                (d.auth_cookie.clone(), Some(from_unix(d.auth_saved_at)))
            }
            Some(d) => (d.auth_cookie.clone(), None),
            None => (String::new(), None),
        }
    }

    /// `SaveAuth`: сохранить куку входа; пустая — стереть её, сессию браузера оставить.
    pub fn save_auth(self: &Arc<Self>, domain: &str, cookie: &str) {
        if domain.is_empty() {
            return;
        }
        let cookie = cookie.trim();
        let mut g = self.inner.lock().unwrap();
        let mut d = self
            .load(&mut g, domain)
            .cloned()
            .unwrap_or_else(|| DomainSession {
                domain: domain.to_string(),
                ..DomainSession::default()
            });
        d.auth_cookie = cookie.to_string();
        d.auth_saved_at = if cookie.is_empty() {
            0
        } else {
            to_unix(SystemTime::now())
        };
        self.store(&mut g, d);
    }

    /// `DeleteAuth`.
    pub fn delete_auth(self: &Arc<Self>, domain: &str) {
        self.save_auth(domain, "");
    }

    pub(crate) fn save_flare(self: &Arc<Self>, domain: &str, sess: &FlareSession) {
        if domain.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let mut d = self
            .load(&mut g, domain)
            .cloned()
            .unwrap_or_else(|| DomainSession {
                domain: domain.to_string(),
                ..DomainSession::default()
            });
        d.flare_cookie = sess.cookies.clone();
        d.flare_user_agent = sess.user_agent.clone();
        d.flare_obtained = to_unix(sess.obtained);
        self.store(&mut g, d);
    }

    pub(crate) fn delete_flare(self: &Arc<Self>, domain: &str) {
        if domain.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let Some(mut d) = self.load(&mut g, domain).cloned() else {
            return;
        };
        d.flare_cookie.clear();
        d.flare_user_agent.clear();
        d.flare_obtained = 0;
        self.store(&mut g, d);
    }

    /// `listFlareSessions`: действующие сессии браузера со всех файлов; у
    /// просроченных стирается только половина браузера, кука входа остаётся.
    pub(crate) fn flare_sessions(self: &Arc<Self>, ttl: Duration) -> HashMap<String, FlareSession> {
        let mut out = HashMap::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        let mut g = self.inner.lock().unwrap();
        let now = SystemTime::now();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(domain) = name.strip_suffix(".json") else {
                continue;
            };
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(d) = self.load(&mut g, domain).cloned() else {
                continue;
            };
            if d.flare_cookie.is_empty() {
                continue;
            }
            let obtained = from_unix(d.flare_obtained);
            if now.duration_since(obtained).unwrap_or_default() > ttl {
                let mut d = d;
                d.flare_cookie.clear();
                d.flare_user_agent.clear();
                d.flare_obtained = 0;
                self.store(&mut g, d);
                continue;
            }
            out.insert(
                domain.to_string(),
                FlareSession {
                    cookies: d.flare_cookie,
                    user_agent: d.flare_user_agent,
                    browser_id: String::new(),
                    obtained,
                },
            );
        }
        out
    }
}

/// Запись через временный файл с правами 0600: в файле — вход в аккаунт.
fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    use ulov_config::UnixMode;
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    let res = opts
        .unix_mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(body))
        .and_then(|_| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_from_host_like_go() {
        assert_eq!(
            domain_from_host("https://RuTracker.org/forum/"),
            "rutracker.org"
        );
        assert_eq!(domain_from_host("kinozal.tv:8080"), "kinozal.tv");
        assert_eq!(domain_from_host("  "), "");
        assert_eq!(domain_from_host("http://toloka.to"), "toloka.to");
    }

    #[test]
    fn auth_and_flare_halves_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path());
        store.save_auth("a.org", " bb_session=S ");
        let sess = FlareSession {
            cookies: "cf_clearance=C".into(),
            user_agent: "UA".into(),
            browser_id: String::new(),
            obtained: SystemTime::now(),
        };
        store.save_flare("a.org", &sess);
        let file = dir.path().join("a.org.json");
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["auth_cookie"], "bb_session=S");
        assert_eq!(raw["flare_cookie"], "cf_clearance=C");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Новый экземпляр читает то же с диска.
        let again = SessionStore::open(dir.path());
        assert_eq!(again.load_auth("a.org").0, "bb_session=S");
        assert!(again.load_auth("a.org").1.is_some());
        assert_eq!(
            again.flare_sessions(Duration::from_secs(3600))["a.org"].cookies,
            "cf_clearance=C"
        );

        again.delete_flare("a.org");
        assert_eq!(
            again.load_auth("a.org").0,
            "bb_session=S",
            "кука входа должна остаться"
        );
        again.delete_auth("a.org");
        assert!(!file.exists(), "пустой файл удаляется");
    }

    #[test]
    fn expired_flare_half_is_dropped_auth_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("b.org.json"),
            r#"{"domain":"b.org","auth_cookie":"uid=1","auth_saved_at":5,"flare_cookie":"cf_clearance=x","flare_user_agent":"UA","flare_obtained":100}"#,
        )
        .unwrap();
        let store = SessionStore::open(dir.path());
        assert!(store.flare_sessions(Duration::from_secs(3600)).is_empty());
        let raw = std::fs::read_to_string(dir.path().join("b.org.json")).unwrap();
        assert_eq!(
            raw,
            r#"{"domain":"b.org","auth_cookie":"uid=1","auth_saved_at":5}"#
        );
    }

    #[test]
    fn broken_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("c.org.json"), "{broken").unwrap();
        let store = SessionStore::open(dir.path());
        assert_eq!(store.load_auth("c.org"), (String::new(), None));
        store.save_auth("c.org", "x=1");
        assert!(
            std::fs::read_to_string(dir.path().join("c.org.json"))
                .unwrap()
                .contains("x=1")
        );
    }
}
