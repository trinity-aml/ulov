//! Строки кук: слияние, удаление кук Cloudflare, имена для лога.
//!
//! Значение куки — это вход в аккаунт, поэтому в лог идут только имена
//! ([`cookie_names`]), даже при ошибке: в ответе на неудачный вход обычно
//! приходит свежая сессия, а на трекере за Cloudflare — ещё и `cf_clearance`.

use crate::flare::Cookie;

/// Куки, которые выдаёт Cloudflare. Они привязаны к клиенту, который их
/// получил, поэтому сохранённая копия устаревает независимо от куки входа.
const CF_MANAGED: [&str; 2] = ["cf_clearance", "__cf_bm"];

/// `mergeCookies`: `base` и `over` в одну строку; при совпадении имени
/// побеждает `over`. Части `base` без `=` отбрасываются, части `over` — нет.
pub fn merge_cookies(base: &str, over: &str) -> String {
    if base.is_empty() {
        return over.to_string();
    }
    if over.is_empty() {
        return base.to_string();
    }
    let over_names: Vec<&str> = over
        .split(';')
        .map(str::trim)
        .filter_map(|p| p.find('=').filter(|&eq| eq > 0).map(|eq| p[..eq].trim()))
        .collect();
    let mut parts: Vec<&str> = base
        .split(';')
        .map(str::trim)
        .filter(|p| {
            p.find('=')
                .filter(|&eq| eq > 0)
                .is_some_and(|eq| !over_names.contains(&p[..eq].trim()))
        })
        .collect();
    parts.extend(over.split(';').map(str::trim).filter(|p| !p.is_empty()));
    parts.join("; ")
}

/// `stripCFManagedCookies`: строка кук без `cf_clearance` и `__cf_bm`;
/// остальные куки не трогаются. Без «cf» в строке возвращается как есть.
pub fn strip_cf_managed(cookie: &str) -> String {
    if cookie.is_empty() || !cookie.contains("cf") {
        return cookie.to_string();
    }
    cookie
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter(|p| {
            let name = match p.find('=') {
                Some(eq) if eq > 0 => p[..eq].trim(),
                _ => p,
            };
            !CF_MANAGED.contains(&name)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// `callerHasClearance`: принёс ли вызывающий свою `cf_clearance`.
pub fn caller_has_clearance(cookie: &str) -> bool {
    cookie.contains("cf_clearance=")
}

/// `CookieNames`: имена кук без значений, через пробел, без повторов и без
/// атрибутов `Set-Cookie`; `none`, если имён нет.
pub fn cookie_names<S: AsRef<str>>(cookies: &[S]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for raw in cookies {
        for part in raw.as_ref().split(';').map(str::trim) {
            let Some((name, _)) = part.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() || is_cookie_attribute(name) || names.contains(&name) {
                continue;
            }
            names.push(name);
        }
    }
    if names.is_empty() {
        "none".into()
    } else {
        names.join(" ")
    }
}

fn is_cookie_attribute(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "path"
            | "domain"
            | "expires"
            | "max-age"
            | "samesite"
            | "secure"
            | "httponly"
            | "partitioned"
            | "priority"
    )
}

/// `parseBrowserCookies`: строка кук → куки для браузера. Домен пустой:
/// библиотека берёт его из адреса, на который переходит браузер.
pub fn parse_browser_cookies(cookie: &str) -> Vec<Cookie> {
    cookie
        .split(';')
        .map(str::trim)
        .filter_map(|part| {
            let eq = part.find('=').filter(|&eq| eq > 0)?;
            let name = part[..eq].trim();
            (!name.is_empty()).then(|| Cookie {
                name: name.to_string(),
                value: part[eq + 1..].trim().to_string(),
                path: "/".into(),
                ..Cookie::default()
            })
        })
        .collect()
}

/// Отпечаток набора кук без учёта порядка: то же множество в другом порядке —
/// не изменение. В Go — первые 8 байт SHA-256; здесь отпечаток живёт только в
/// памяти, поэтому достаточно самой отсортированной строки.
pub(crate) fn cookie_fingerprint(cookies: &[Cookie]) -> String {
    let mut parts: Vec<String> = cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect();
    parts.sort();
    parts.join(";")
}

/// `cookieNameList`: имена кук для браузера, через пробел, без значений.
pub fn cookie_name_list(cookies: &[Cookie]) -> String {
    cookies
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Куки ответа браузера строкой `a=1; b=2`.
pub(crate) fn join_cookies(cookies: &[Cookie]) -> String {
    cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_cf_managed_like_go() {
        let cases = [
            ("", ""),
            ("bb_session=SECRET", "bb_session=SECRET"),
            ("cf_clearance=X", ""),
            ("cf_clearance=X; bb_session=S", "bb_session=S"),
            (
                "bb_session=S; cf_clearance=X; bb_guid=G",
                "bb_session=S; bb_guid=G",
            ),
            ("__cf_bm=B; bb_session=S", "bb_session=S"),
            ("  bb_session=S ;  cf_clearance=X  ", "bb_session=S"),
            (
                "cfduid_legacy=1; my_cf_clearance=2",
                "cfduid_legacy=1; my_cf_clearance=2",
            ),
            (
                "PHPSESSID=abc; uid=42; pass=deadbeef",
                "PHPSESSID=abc; uid=42; pass=deadbeef",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(strip_cf_managed(input), want, "{input:?}");
        }
    }

    /// `TestFreshClearanceBeatsTheOneStoredWithAuth`.
    #[test]
    fn fresh_clearance_beats_the_one_stored_with_auth() {
        let post_cookie = merge_cookies("", "cf_clearance=OLD_FROM_LOGIN; bb_guid=g1");
        let saved_auth = merge_cookies(&post_cookie, "bb_session=SECRET");
        assert!(saved_auth.contains("cf_clearance=OLD_FROM_LOGIN"));
        let sent = merge_cookies(
            "cf_clearance=FRESH_FROM_SOLVE; bb_guid=g2",
            &strip_cf_managed(&saved_auth),
        );
        assert!(!sent.contains("OLD_FROM_LOGIN"), "{sent}");
        assert!(sent.contains("cf_clearance=FRESH_FROM_SOLVE"), "{sent}");
        assert!(sent.contains("bb_session=SECRET"), "{sent}");
        assert_eq!(sent.matches("cf_clearance=").count(), 1, "{sent}");
    }

    #[test]
    fn merge_like_go() {
        assert_eq!(merge_cookies("a=1; b=2", "b=3; c"), "a=1; b=3; c");
        assert_eq!(merge_cookies(" a=1 ; junk ; =x", "c=3"), "a=1; c=3");
        assert_eq!(merge_cookies("", " x=1 "), " x=1 ");
        assert_eq!(merge_cookies(" x=1 ", ""), " x=1 ");
    }

    #[test]
    fn cookie_names_like_go() {
        assert_eq!(cookie_names(&["uid=12345; pass=deadbeefcafe"]), "uid pass");
        assert_eq!(
            cookie_names(&["bb_session=abc; Path=/; HttpOnly; Secure; Max-Age=3600"]),
            "bb_session"
        );
        assert_eq!(cookie_names(&["a=1; a=2", "a=3; b=4"]), "a b");
        assert_eq!(cookie_names(&[""]), "none");
        assert_eq!(cookie_names(&["HttpOnly"]), "none");
        let got =
            cookie_names(&["cf_clearance=SECRET_VALUE_XYZ; bb_session=ANOTHER_SECRET; Path=/"]);
        assert_eq!(got, "cf_clearance bb_session");
    }

    #[test]
    fn browser_cookies() {
        let got = parse_browser_cookies("bb_session=abc; bb_ssl=1; novalue; =x");
        assert_eq!(cookie_name_list(&got), "bb_session bb_ssl");
        assert!(got.iter().all(|c| c.path == "/" && c.domain.is_empty()));
        assert_eq!(
            cookie_fingerprint(&parse_browser_cookies("a=1; b=2")),
            cookie_fingerprint(&parse_browser_cookies("b=2; a=1"))
        );
        assert!(!cookie_name_list(&parse_browser_cookies("bb_session=SECRET")).contains("SECRET"));
    }
}
