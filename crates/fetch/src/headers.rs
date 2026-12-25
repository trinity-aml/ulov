//! Заголовки навигации Chrome и их порядок (`core/tlsclient.go`).
//!
//! Порядок заголовков HTTP/2 сам входит в отпечаток, поэтому заголовки
//! задаются явно и в порядке Chrome, а не набором `wreq-util`: без явного
//! `accept-encoding` `wreq` подставляет `zstd,gzip,deflate,br` не на своём месте.

/// User-Agent по умолчанию. Версия — та, что у CloakBrowser (146), который
/// получает `cf_clearance`; TLS-профиль подобран по его ClientHello отдельно
/// (см. `client.rs`). Менять только вместе и после замера `prototypes/tls-probe`.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

/// Что Go-клиент (fhttp) добавляет сам, если вызывающий не задал.
pub(crate) const ACCEPT_ENCODING: &str = "gzip, deflate, br";

/// `chromeHeaderOrder`: порядок, в котором Chrome отправляет эти заголовки.
pub(crate) const CHROME_HEADER_ORDER: [&str; 20] = [
    "host",
    "connection",
    "cache-control",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "upgrade-insecure-requests",
    "user-agent",
    "content-type",
    "accept",
    "origin",
    "referer",
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-user",
    "sec-fetch-dest",
    "accept-encoding",
    "accept-language",
    "cookie",
    "priority",
];

/// `chromeNavigationHeaders`: что CloakBrowser 146 отправил при переходе на
/// страницу (замер jacred-go 2026-11-13), в том же порядке. `sec-fetch-site`
/// зависит от Referer — см. [`sec_fetch_site`].
pub(crate) const NAVIGATION_HEADERS: [(&str, &str); 10] = [
    (
        "sec-ch-ua",
        r#""Chromium";v="146", "Not-A.Brand";v="24", "Google Chrome";v="146""#,
    ),
    ("sec-ch-ua-mobile", "?0"),
    ("sec-ch-ua-platform", r#""Linux""#),
    ("upgrade-insecure-requests", "1"),
    (
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
    ),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-user", "?1"),
    ("sec-fetch-dest", "document"),
    ("accept-language", "en-US,en;q=0.9"),
    ("priority", "u=0, i"),
];

/// `secFetchSite`: что Chrome поставил бы в Sec-Fetch-Site. Без Referer —
/// `none`; тот же хост — `same-origin`; иначе `cross-site` (`same-site`
/// требует списка публичных суффиксов, его нет и в Go).
pub fn sec_fetch_site(raw_url: &str, referer: &str) -> &'static str {
    if referer.is_empty() {
        return "none";
    }
    let Some(target) = host_port(raw_url) else {
        return "cross-site";
    };
    match host_port(referer) {
        Some(from) if !from.is_empty() && from.eq_ignore_ascii_case(&target) => "same-origin",
        _ => "cross-site",
    }
}

/// Хост с портом (`url.URL.Host`); `None`, если адрес без схемы.
fn host_port(raw: &str) -> Option<String> {
    let (_, rest) = raw.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = &rest[..end];
    Some(auth.rsplit_once('@').map_or(auth, |(_, h)| h).to_string())
}

/// `samePage`: браузер оказался на той же странице, что просили — хост, путь
/// (без завершающего `/`) и запрос, без фрагмента. Пустой `got` — да: старые
/// версии библиотеки конечный адрес не сообщают.
pub fn same_page(got: &str, want: &str) -> bool {
    if got.trim().is_empty() {
        return true;
    }
    normalize_page(got) == normalize_page(want)
}

fn normalize_page(raw: &str) -> String {
    let raw = raw.trim();
    let no_frag = raw.split_once('#').map_or(raw, |(a, _)| a);
    let (host, path, query) = match no_frag.split_once("://") {
        Some((_, rest)) => {
            let end = rest.find(['/', '?']).unwrap_or(rest.len());
            let auth = &rest[..end];
            let host = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
            let host = strip_port(host);
            let (path, query) = rest[end..].split_once('?').unwrap_or((&rest[end..], ""));
            (host.to_ascii_lowercase(), path, query)
        }
        None => {
            let (path, query) = no_frag.split_once('?').unwrap_or((no_frag, ""));
            (String::new(), path, query)
        }
    };
    let mut p = escape_path(path);
    if p.ends_with('/') {
        p.pop();
    }
    if p.is_empty() {
        p.push('/');
    }
    format!("{host}{p}?{query}")
}

fn strip_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').map_or(host, |(h, _)| h);
    }
    match host.rsplit_once(':') {
        Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    }
}

/// Как `EscapedPath` для пути, который уже в нормальной форме: байты вне ASCII
/// и пробел — `%XX` в верхнем регистре, имеющиеся `%XX` остаются.
fn escape_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b >= 0x80 || b == b' ' {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push(b as char);
        }
    }
    out
}

/// `textproto.CanonicalMIMEHeaderKey`: ключ, под которым `Header.Set` в Go
/// хранит заголовок (`x-csrf-token` → `X-Csrf-Token`). Имя с недопустимым
/// символом остаётся как есть. Крайние случаи сверены с Go 1.26.
pub(crate) fn go_canonical(name: &str) -> String {
    let token = |c: u8| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c);
    if !name.bytes().all(token) {
        return name.to_string();
    }
    let mut upper = true;
    name.bytes()
        .map(|c| {
            let out = if upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            upper = c == b'-';
            out as char
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_keys_like_go() {
        for (name, want) in [
            ("x-csrf-token", "X-Csrf-Token"),
            ("SEC-CH-UA", "Sec-Ch-Ua"),
            ("content-length", "Content-Length"),
            ("www-authenticate", "Www-Authenticate"),
            ("x_foo", "X_foo"),
            ("1a-b", "1a-B"),
            ("x:y", "x:y"),
            ("bad name", "bad name"),
            ("a--b", "A--B"),
        ] {
            assert_eq!(go_canonical(name), want, "{name}");
        }
    }

    /// `TestSamePage` из jacred-go.
    #[test]
    fn same_page_like_go() {
        let cases = [
            (
                "https://rutracker.org/forum/viewforum.php?f=2090",
                "https://rutracker.org/forum/viewforum.php?f=2090",
                true,
            ),
            (
                "https://bitru.org/browse/",
                "https://bitru.org/browse",
                true,
            ),
            (
                "https://RuTracker.org/forum/index.php",
                "https://rutracker.org/forum/index.php",
                true,
            ),
            (
                "https://rutor.is/browse/0#top",
                "https://rutor.is/browse/0",
                true,
            ),
            (
                "https://rutracker.org/forum/index.php",
                "https://rutracker.org/forum/viewforum.php?f=2090",
                false,
            ),
            (
                "https://rutracker.org/forum/viewforum.php?f=1",
                "https://rutracker.org/forum/viewforum.php?f=2090",
                false,
            ),
            (
                "https://mirror.rutor.is/browse/0",
                "https://rutor.is/browse/0",
                false,
            ),
            ("", "https://rutracker.org/forum/viewforum.php?f=2090", true),
            // Сверх Go-шных: порт не входит в Hostname, путь «/» и пустой равны.
            ("https://kinozal.tv/", "https://kinozal.tv", true),
            ("https://a.org:443/x", "https://a.org/x/", true),
        ];
        for (got, want, same) in cases {
            assert_eq!(same_page(got, want), same, "{got} vs {want}");
        }
    }

    #[test]
    fn sec_fetch_site_like_go() {
        assert_eq!(sec_fetch_site("https://a.org/x", ""), "none");
        assert_eq!(
            sec_fetch_site("https://a.org/x", "https://A.org/y"),
            "same-origin"
        );
        assert_eq!(
            sec_fetch_site("https://a.org/x", "https://yandex.ru/"),
            "cross-site"
        );
        assert_eq!(sec_fetch_site("https://a.org/x", "garbage"), "cross-site");
    }

    /// `TestEveryDefaultHeaderIsOrdered`: каждый заголовок по умолчанию есть в порядке.
    #[test]
    fn every_default_header_is_ordered() {
        for (name, _) in NAVIGATION_HEADERS {
            assert!(CHROME_HEADER_ORDER.contains(&name), "{name} не упорядочен");
        }
        for name in ["sec-fetch-site", "accept-encoding", "user-agent", "cookie"] {
            assert!(CHROME_HEADER_ORDER.contains(&name), "{name} не упорядочен");
        }
    }
}
