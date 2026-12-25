//! Запрос с TLS- и HTTP/2-отпечатком Chrome (`doHTTP` и `clientFor` из
//! `core/fetcher.go` и `core/tlsclient.go`).
//!
//! Профиль `wreq-util` — `Chrome146`: его ClientHello совпадает с CloakBrowser
//! 146 и с Go-профилем `Chrome_144` (замер `prototypes/tls-probe` 2026-12-18:
//! JA4 `t13d1516h2_8daaf6152771_d8a2da3f94cd`). Заголовки — свои, в порядке
//! Chrome; `wreq` при явном `accept-encoding` распаковывает тело ровно один
//! раз и снимает `Content-Encoding`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use futures_util::StreamExt;
use wreq::cookie::{CookieStore, Cookies};
use wreq::header::{HeaderMap, HeaderName, HeaderValue, OrigHeaderMap};
use wreq::{Client, IntoEmulation, Method, Proxy, Uri, Version, redirect};
use wreq_util::{Emulation, Platform, Profile};

use crate::error::FetchError;
use crate::headers::{
    ACCEPT_ENCODING, CHROME_HEADER_ORDER, NAVIGATION_HEADERS, go_canonical, sec_fetch_site,
};
use crate::proxy::FetchProfile;

const TIMEOUT: Duration = Duration::from_secs(30);
/// Тело длиннее обрезается, как `io.LimitReader` в Go.
const BODY_LIMIT: usize = 5 << 20;

/// Ответ. `headers` нет, если страницу отдал браузер: он заголовков не сообщает.
#[derive(Clone, Debug, Default)]
pub struct FetchResult {
    pub body: Vec<u8>,
    pub status: u16,
    pub headers: Option<HeaderMap>,
}

impl FetchResult {
    /// Тело как UTF-8; негодные байты заменяются. Для windows-1251 — [`crate::decode_cp1251`].
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Значения заголовков `Set-Cookie`.
    pub fn set_cookies(&self) -> Vec<String> {
        self.headers
            .iter()
            .flat_map(|h| h.get_all("set-cookie"))
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect()
    }

    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .as_ref()?
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
    }
}

/// Клиенты по сетевому пути: у каждого свой пул соединений.
#[derive(Default)]
pub(crate) struct Clients {
    map: Mutex<HashMap<FetchProfile, Client>>,
}

impl Clients {
    fn get(&self, p: &FetchProfile) -> Result<Client, FetchError> {
        let mut map = self.map.lock().unwrap();
        if let Some(c) = map.get(p) {
            return Ok(c.clone());
        }
        let c = build(p)?;
        map.insert(p.clone(), c.clone());
        Ok(c)
    }

    /// Запрос. Заголовки вызывающего (`user_agent`, `content_type`, `cookie`,
    /// `extra`) главнее заголовков навигации Chrome, которые дополняют их.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send(
        &self,
        method: &str,
        raw_url: &str,
        cookie: &str,
        user_agent: &str,
        content_type: &str,
        body: Option<&[u8]>,
        extra: &[(String, String)],
        profile: &FetchProfile,
    ) -> Result<FetchResult, FetchError> {
        let client = self.get(profile)?;
        let method = if method.trim().is_empty() {
            "GET"
        } else {
            method
        };
        let method = Method::from_bytes(method.as_bytes())
            .map_err(|_| FetchError::Request(format!("bad method {method}")))?;
        let body = body.filter(|b| !b.is_empty());
        let headers = request_headers(raw_url, user_agent, content_type, extra)?;
        let order = header_order(raw_url, extra, body.is_some());
        let mut req = client
            .request(method, raw_url)
            .headers(headers)
            .orig_headers(order);
        // Как `Header.Set` в Go: `Cookie` среди дополнительных заголовков заменяет куку.
        let cookie = extra
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            .map_or(cookie, |(_, v)| v.as_str());
        if !cookie.is_empty() {
            req = req.cookie_provider(OneCookie::new(raw_url, cookie)?);
        }
        if let Some(b) = body {
            req = req.body(b.to_vec());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| FetchError::Request(e.to_string()))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let mut stream = resp.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| FetchError::Request(e.to_string()))?;
            let room = BODY_LIMIT - body.len();
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if body.len() >= BODY_LIMIT {
                break;
            }
        }
        Ok(FetchResult {
            body,
            status,
            headers: Some(headers),
        })
    }
}

fn build(p: &FetchProfile) -> Result<Client, FetchError> {
    let mut emulation = Emulation::builder()
        .profile(Profile::Chrome146)
        .platform(Platform::Linux)
        .headers(false)
        .build()
        .into_emulation();
    // Без возобновления TLS-сессий, как профиль `Chrome_144` в Go: у него нет
    // `pre_shared_key`, и tls-client не заводит кэш сессий. С возобновлением
    // ClientHello второго соединения к хосту несёт 17 расширений вместо 16
    // (другой JA4), а проверен на проде отпечаток без него.
    if let Some(tls) = emulation.tls_options.as_mut() {
        tls.pre_shared_key = false;
    }
    let mut b = Client::builder()
        .emulation(emulation)
        .timeout(TIMEOUT)
        // У клиента wreq по умолчанию редиректы выключены, у Go — до 10.
        .redirect(if p.no_redirect {
            redirect::Policy::none()
        } else {
            redirect::Policy::limited(10)
        })
        // Явный Referer вызывающего идёт на все шаги редиректа как есть, как
        // в Go. Политика wreq режет его до origin на чужом хосте и убирает,
        // если он https, а следующий шаг — http.
        .referer(false)
        .gzip(true)
        .brotli(true)
        .deflate(true);
    if p.insecure {
        b = b.tls_cert_verification(false).tls_verify_hostname(false);
    }
    b = match p
        .proxy_with_auth()
        .map_err(|e| FetchError::Request(format!("bad proxy url: {e}")))?
    {
        Some(proxy) => b.proxy(
            Proxy::all(proxy.as_str())
                .map_err(|e| FetchError::Request(format!("bad proxy url: {e}")))?,
        ),
        // Как tls-client в Go: без прокси из переменных окружения.
        None => b.no_proxy(),
    };
    b.build()
        .map_err(|e| FetchError::Request(format!("client: {e}")))
}

/// Кука запроса. Отдаётся через хранилище, а не заголовком, потому что
/// её вид зависит от версии соединения: по HTTP/2 Go (как и Chrome) дробит
/// `Cookie` на поля по одной паре (`encodeHeaders` в `net/http`), по HTTP/1.1
/// шлёт одной строкой. Ответные `Set-Cookie` не запоминаются: куками
/// распоряжается вызывающий. После редиректа кука уходит только на тот же
/// хост или его поддомен, как `shouldCopyHeaderOnRedirect` в Go.
struct OneCookie {
    host: String,
    whole: HeaderValue,
    crumbs: Vec<HeaderValue>,
}

impl OneCookie {
    fn new(raw_url: &str, cookie: &str) -> Result<OneCookie, FetchError> {
        let bad = || FetchError::Request("bad value for header cookie".into());
        let whole = HeaderValue::from_bytes(cookie.as_bytes()).map_err(|_| bad())?;
        let crumbs = crumble(cookie)
            .into_iter()
            .map(|c| HeaderValue::from_bytes(c.as_bytes()).map_err(|_| bad()))
            .collect::<Result<_, _>>()?;
        Ok(OneCookie {
            host: crate::fetcher::extract_domain(raw_url),
            whole,
            crumbs,
        })
    }
}

impl CookieStore for OneCookie {
    fn set_cookies(&self, _: &mut dyn Iterator<Item = &HeaderValue>, _: &Uri) {}

    fn cookies(&self, uri: &Uri, version: Version) -> Cookies {
        let host = uri.host().unwrap_or("").to_ascii_lowercase();
        if host != self.host && !host.ends_with(&format!(".{}", self.host)) {
            return Cookies::Empty;
        }
        if version == Version::HTTP_2 {
            Cookies::Uncompressed(self.crumbs.clone())
        } else {
            Cookies::Compressed(self.whole.clone())
        }
    }
}

/// Куки по полю на пару, как в `net/http` для HTTP/2: разрез по `;`,
/// пробелы после него отбрасываются.
fn crumble(cookie: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut v = cookie;
    while let Some(p) = v.find(';') {
        out.push(&v[..p]);
        v = v[p + 1..].trim_start_matches(' ');
    }
    if !v.is_empty() {
        out.push(v);
    }
    out
}

/// Порядок и написание заголовков, как их выводит fhttp в Go.
///
/// Сначала — по `chromeHeaderOrder`, затем те, которых в нём нет, по
/// возрастанию ключа Go (`Header.Set` хранит канонический ключ:
/// `X-Requested-With`). По HTTP/2 fhttp кладёт `content-length` под этим, в
/// нижнем регистре, ключом, и он оказывается после канонических;
/// `accept-encoding` стоит на своём месте в списке. По HTTP/1.1 длина
/// сортируется как `Content-Length`, а `Accept-Encoding` транспорт дописывает
/// последним. Какой будет версия, станет известно только при соединении,
/// поэтому выбор — по схеме: `http://` — HTTP/1.1, `https://` — HTTP/2.
/// Написание (канонический ключ) важно только для HTTP/1.1: по HTTP/2 имена
/// всегда в нижнем регистре.
fn header_order(raw_url: &str, extra: &[(String, String)], body: bool) -> OrigHeaderMap {
    let http1 = raw_url
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
    let mut order = OrigHeaderMap::new();
    for name in CHROME_HEADER_ORDER {
        if !(http1 && name == "accept-encoding") {
            order.insert(go_canonical(name));
        }
    }
    let mut rest: Vec<(String, String)> = extra
        .iter()
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            !CHROME_HEADER_ORDER.contains(&k.as_str()) && k != "content-length"
        })
        .map(|(k, _)| (go_canonical(k), go_canonical(k)))
        .collect();
    if body {
        let key = if http1 {
            "Content-Length"
        } else {
            "content-length"
        };
        rest.push((key.into(), "Content-Length".into()));
    }
    rest.sort();
    rest.dedup();
    for (_, name) in rest {
        order.insert(name);
    }
    if http1 {
        order.insert("Accept-Encoding");
    }
    order
}

/// Заголовки запроса, кроме куки: сначала заданные вызывающим, затем
/// недостающие заголовки навигации Chrome. Пустое значение считается
/// незаданным, как `Header.Get(...) == ""` в Go.
pub(crate) fn request_headers(
    raw_url: &str,
    user_agent: &str,
    content_type: &str,
    extra: &[(String, String)],
) -> Result<HeaderMap, FetchError> {
    let mut set: Vec<(String, String)> = Vec::new();
    let put = |set: &mut Vec<(String, String)>, name: &str, value: &str| {
        let name = name.to_ascii_lowercase();
        set.retain(|(n, _)| *n != name);
        set.push((name, value.to_string()));
    };
    if !user_agent.is_empty() {
        put(&mut set, "user-agent", user_agent);
    }
    if !content_type.is_empty() {
        put(&mut set, "content-type", content_type);
    }
    for (k, v) in extra {
        // Кука — только через хранилище (см. `send`), иначе оно её не подставит.
        if !k.eq_ignore_ascii_case("cookie") {
            put(&mut set, k, v);
        }
    }
    let get = |set: &Vec<(String, String)>, name: &str| {
        set.iter()
            .find(|(n, v)| n == name && !v.is_empty())
            .map(|(_, v)| v.clone())
    };
    for (name, value) in NAVIGATION_HEADERS {
        if get(&set, name).is_none() {
            put(&mut set, name, value);
        }
    }
    if get(&set, "sec-fetch-site").is_none() {
        let referer = get(&set, "referer").unwrap_or_default();
        put(
            &mut set,
            "sec-fetch-site",
            sec_fetch_site(raw_url, &referer),
        );
    }
    if get(&set, "accept-encoding").is_none() {
        put(&mut set, "accept-encoding", ACCEPT_ENCODING);
    }
    let mut headers = HeaderMap::new();
    for (name, value) in set {
        let n = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| FetchError::Request(format!("bad header name {name}")))?;
        let v = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| FetchError::Request(format!("bad value for header {name}")))?;
        headers.insert(n, v);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_headers_fill_the_gaps() {
        let h = request_headers("https://a.org/", "UA", "", &[]).unwrap();
        for (name, value) in NAVIGATION_HEADERS {
            assert_eq!(h[name], value, "{name}");
        }
        assert_eq!(h["sec-fetch-site"], "none");
        assert_eq!(h["accept-encoding"], ACCEPT_ENCODING);

        let extra = vec![
            ("Accept".to_string(), "application/x-bittorrent".to_string()),
            ("Referer".to_string(), "https://www.google.com/".to_string()),
        ];
        let h = request_headers("https://a.org/", "UA", "", &extra).unwrap();
        assert_eq!(h["accept"], "application/x-bittorrent");
        assert_eq!(h["sec-fetch-site"], "cross-site");
        assert!(h.get("cookie").is_none());
    }

    fn order_of(url: &str, extra: &[&str], body: bool) -> Vec<String> {
        let extra: Vec<(String, String)> = extra
            .iter()
            .map(|k| (k.to_string(), "v".to_string()))
            .collect();
        let order = header_order(url, &extra, body);
        // Только хвост после списка Chrome — он и зависит от запроса.
        let all: Vec<String> = order
            .iter()
            .map(|(_, c)| String::from_utf8_lossy(c.as_ref()).into_owned())
            .collect();
        assert_eq!(all[..3], ["Host", "Connection", "Cache-Control"]);
        let tail = all.iter().position(|n| n == "Priority").unwrap() + 1;
        all[tail..].to_vec()
    }

    #[test]
    fn unlisted_headers_are_ordered_like_fhttp() {
        let extra = [
            "Zz",
            "X-Requested-With",
            "x-csrf-token",
            "Referer",
            "cookie",
        ];
        assert_eq!(
            order_of("https://a.org/", &extra, true),
            ["X-Csrf-Token", "X-Requested-With", "Zz", "Content-Length"]
        );
        assert_eq!(
            order_of("http://a.org/", &extra, true),
            [
                "Content-Length",
                "X-Csrf-Token",
                "X-Requested-With",
                "Zz",
                "Accept-Encoding"
            ]
        );
        assert_eq!(order_of("https://a.org/", &[], false), Vec::<String>::new());
        assert_eq!(
            order_of("https://a.org/", &["y", "x_b"], false),
            ["X_b", "Y"]
        );
    }

    #[test]
    fn cookies_crumble_like_go_http2() {
        assert_eq!(
            crumble("sid=1; cf_clearance=x"),
            ["sid=1", "cf_clearance=x"]
        );
        assert_eq!(crumble("a=1;b=2;  c=3"), ["a=1", "b=2", "c=3"]);
        assert_eq!(crumble("a=1;"), ["a=1"]);
        assert_eq!(crumble("a=1;;b"), ["a=1", "", "b"]);
    }
}
