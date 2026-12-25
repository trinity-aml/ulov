//! Выбор прокси для запроса (`core/proxy.go`).
//!
//! Запись `globalproxy` с `pattern` действует на адреса, которые с ним
//! совпадают, у любого трекера. `useproxy: true` выбирает только запись без
//! `pattern`. Раньше в Go `useproxy` брал первую непустую запись, а конфиг по
//! умолчанию содержит `{pattern: \.onion, list: [socks5://127.0.0.1:9050]}`, —
//! и kinozal с rutracker на проде ходили через Tor, где Cloudflare отклонял
//! каждый повтор `cf_clearance` и каждый вход.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use ulov_config::Config;

/// Сетевой путь запроса: прокси и проверка TLS. По нему кэшируются клиенты,
/// так что у каждого сочетания свой пул соединений. Пустой — напрямую,
/// с проверкой сертификата.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct FetchProfile {
    pub(crate) proxy_url: String,
    pub(crate) use_auth: bool,
    pub(crate) user: String,
    pub(crate) pass: String,
    pub(crate) insecure: bool,
    /// Не следовать редиректам: вход получает сессию в `Set-Cookie` на 302.
    pub(crate) no_redirect: bool,
}

impl std::fmt::Debug for FetchProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchProfile")
            .field("proxied", &!self.proxy_url.is_empty())
            .field("use_auth", &self.use_auth)
            .field("insecure", &self.insecure)
            .field("no_redirect", &self.no_redirect)
            .finish_non_exhaustive()
    }
}

impl FetchProfile {
    /// `profileForURL`.
    pub fn for_url(raw_url: &str, use_proxy: bool, insecure: bool, cfg: &Config) -> FetchProfile {
        let (proxy_url, use_auth, user, pass) = pick_proxy(raw_url, use_proxy, cfg);
        FetchProfile {
            proxy_url,
            use_auth,
            user,
            pass,
            insecure,
            no_redirect: false,
        }
    }

    /// Адрес прокси с логином и паролем, если конфиг просит авторизацию;
    /// `None` — напрямую.
    pub(crate) fn proxy_with_auth(&self) -> Result<Option<String>, String> {
        if self.proxy_url.is_empty() {
            return Ok(None);
        }
        let mut u = url::Url::parse(self.proxy_url.trim()).map_err(|e| e.to_string())?;
        if self.use_auth && !self.user.is_empty() {
            u.set_username(&self.user)
                .map_err(|_| "proxy url cannot carry a user".to_string())?;
            u.set_password(Some(&self.pass))
                .map_err(|_| "proxy url cannot carry a password".to_string())?;
        }
        Ok(Some(u.to_string()))
    }
}

/// `pickProxy`: прокси, логин и пароль для адреса.
pub fn pick_proxy(raw_url: &str, use_proxy: bool, cfg: &Config) -> (String, bool, String, String) {
    for gp in &cfg.global_proxy {
        if gp.pattern.is_empty() || gp.list.is_empty() {
            continue;
        }
        if proxy_regex(&gp.pattern).is_some_and(|re| re.is_match(raw_url)) {
            return (
                pick_random(&gp.list),
                gp.use_auth,
                gp.username.clone(),
                gp.password.clone(),
            );
        }
    }
    if use_proxy
        && let Some(gp) = cfg
            .global_proxy
            .iter()
            .find(|gp| gp.pattern.is_empty() && !gp.list.is_empty())
    {
        return (
            pick_random(&gp.list),
            gp.use_auth,
            gp.username.clone(),
            gp.password.clone(),
        );
    }
    (String::new(), false, String::new(), String::new())
}

fn pick_random(list: &[String]) -> String {
    if list.len() == 1 {
        return list[0].clone();
    }
    let r = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    list[(r % list.len() as u64) as usize].clone()
}

/// Скомпилированные шаблоны; негодный шаблон запоминается как `None`.
static PROXY_REGEX: LazyLock<Mutex<HashMap<String, Option<Regex>>>> =
    LazyLock::new(Default::default);

fn proxy_regex(pattern: &str) -> Option<Regex> {
    let mut cache = PROXY_REGEX.lock().unwrap();
    cache
        .entry(pattern.to_string())
        .or_insert_with(|| Regex::new(pattern).ok())
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ulov_config::ProxySettings;

    /// `TestUseProxyDoesNotHijackAScopedEntry` и `TestAPatternAppliesWithoutUseProxy`.
    #[test]
    fn default_config_scopes_tor_to_onion() {
        let cfg = Config::defaults();
        assert!(!cfg.global_proxy.is_empty() && !cfg.global_proxy[0].pattern.is_empty());
        assert_eq!(
            pick_proxy("https://rutracker.org/forum/login.php", true, &cfg).0,
            ""
        );
        let want = cfg.global_proxy[0].list[0].clone();
        for use_proxy in [false, true] {
            assert_eq!(
                pick_proxy("http://abcdef.onion/page", use_proxy, &cfg).0,
                want
            );
        }
    }

    /// `TestUseProxySelectsTheUnscopedEntry`.
    #[test]
    fn use_proxy_selects_the_unscoped_entry() {
        let cfg = Config {
            global_proxy: vec![
                ProxySettings {
                    pattern: r"\.onion".into(),
                    list: vec!["socks5://127.0.0.1:9050".into()],
                    ..ProxySettings::default()
                },
                ProxySettings {
                    list: vec!["http://proxy.example:8080".into()],
                    use_auth: true,
                    username: "u".into(),
                    password: "p".into(),
                    ..ProxySettings::default()
                },
            ],
            ..Config::defaults()
        };
        let (url, auth, user, pass) = pick_proxy("https://rutracker.org/", true, &cfg);
        assert_eq!(
            (url.as_str(), auth, user.as_str(), pass.as_str()),
            ("http://proxy.example:8080", true, "u", "p")
        );
        assert_eq!(pick_proxy("https://rutracker.org/", false, &cfg).0, "");
        assert_eq!(
            pick_proxy("http://abcdef.onion/", true, &cfg).0,
            "socks5://127.0.0.1:9050"
        );

        let p = FetchProfile::for_url("https://rutracker.org/", true, false, &cfg);
        assert_eq!(
            p.proxy_with_auth().unwrap().unwrap(),
            "http://u:p@proxy.example:8080/"
        );
        assert!(
            !format!("{p:?}").contains(":p@"),
            "пароль прокси не должен попадать в отладочный вывод"
        );
    }
}
