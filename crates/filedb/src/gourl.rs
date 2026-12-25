//! Разбор и экранирование URL так, как это делает пакет `net/url` в Go.
//!
//! Значения хранятся байтами, а не строками: `%FF` в magnet-ссылке Go
//! раскодирует в байт, который не является UTF-8, и при сборке ссылки заново
//! пишет его обратно как `%FF`. Строка Rust такой байт не удержала бы.

use std::collections::HashMap;

/// `url.Values`: имя параметра → значения в порядке появления.
#[derive(Debug, Default, Clone)]
pub struct Values {
    map: HashMap<Vec<u8>, Vec<Vec<u8>>>,
}

impl Values {
    /// Первое значение параметра (`Values.Get`); нет параметра — `None`.
    pub fn first(&self, key: &str) -> Option<&[u8]> {
        self.map.get(key.as_bytes())?.first().map(Vec::as_slice)
    }

    /// `Values.Get` строкой: нет параметра — пустая строка, негодный UTF-8
    /// заменяется на U+FFFD.
    pub fn get(&self, key: &str) -> String {
        self.first(key)
            .map(|v| String::from_utf8_lossy(v).into_owned())
            .unwrap_or_default()
    }

    /// Все значения параметра (`Values[key]`).
    pub fn all(&self, key: &str) -> &[Vec<u8>] {
        self.map.get(key.as_bytes()).map_or(&[], Vec::as_slice)
    }

    /// Есть ли параметр хотя бы с одним значением (`v, ok := q[key]; ok && len(v) > 0`).
    pub fn has(&self, key: &str) -> bool {
        !self.all(key).is_empty()
    }

    /// Имена параметров, по порядку байтов. У Go порядок обхода карты случайный;
    /// здесь он постоянный.
    pub fn keys(&self) -> Vec<&[u8]> {
        let mut keys: Vec<&[u8]> = self.map.keys().map(Vec::as_slice).collect();
        keys.sort_unstable();
        keys
    }
}

/// `url.ParseQuery` с отброшенной ошибкой: пары через `&`; пара с `;` и пара с
/// негодным `%`-кодом пропускаются, пустые пары тоже.
pub fn parse_query(query: &str) -> Values {
    let mut out = Values::default();
    for pair in query.split('&') {
        if pair.is_empty() || pair.contains(';') {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (Some(key), Some(value)) = (query_unescape(key), query_unescape(value)) else {
            continue;
        };
        out.map.entry(key).or_default().push(value);
    }
    out
}

/// `url.QueryUnescape`: `+` — пробел, `%XX` — байт; `%` без двух
/// шестнадцатеричных цифр — ошибка (`None`).
pub fn query_unescape(s: &str) -> Option<Vec<u8>> {
    unescape(s.as_bytes(), true)
}

fn unescape(b: &[u8], plus_is_space: bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hi = hex_val(*b.get(i + 1)?)?;
                let lo = hex_val(*b.get(i + 2)?)?;
                out.push(hi << 4 | lo);
                i += 3;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// `url.QueryEscape`: буквы, цифры и `-_.~` как есть, пробел — `+`,
/// остальное — `%XX` заглавными.
pub fn query_escape(b: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(b.len());
    for &c in b {
        match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(c as char)
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(HEX[usize::from(c >> 4)] as char);
                out.push(HEX[usize::from(c & 15)] as char);
            }
        }
    }
    out
}

/// `url.Parse(raw)` и затем `u.Query()`. `None` — там, где `url.Parse`
/// возвращает ошибку: управляющий символ до `#`, `:` в самом начале, `:` в
/// первом сегменте пути без схемы, негодный `%`-код во фрагменте. Запрос — всё
/// после первого `?` до `#`. Разбор адреса сервера в `//host` не повторён:
/// magnet-ссылки его не содержат.
pub fn parse_url_query(raw: &str) -> Option<Values> {
    let (rest, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    if rest.bytes().any(|c| c < 0x20 || c == 0x7f) {
        return None;
    }
    // getScheme: схема — буквы, затем буквы, цифры и `+-.` до двоеточия.
    let mut has_scheme = false;
    let mut after_scheme = rest;
    for (i, c) in rest.bytes().enumerate() {
        match c {
            b'a'..=b'z' | b'A'..=b'Z' => {}
            b'0'..=b'9' | b'+' | b'-' | b'.' if i > 0 => {}
            b':' if i == 0 => return None,
            b':' => {
                has_scheme = true;
                after_scheme = &rest[i + 1..];
                break;
            }
            _ => break,
        }
    }
    unescape(fragment.as_bytes(), false)?;
    // Одинокий `?` в конце (`ForceQuery`) — пустой запрос.
    let (path, query) = after_scheme.split_once('?').unwrap_or((after_scheme, ""));
    if !has_scheme && !path.starts_with('/') {
        let segment = path.split('/').next().unwrap_or("");
        if segment.contains(':') {
            return None;
        }
    }
    Some(parse_query(query))
}

/// Часть адреса, по правилам которой экранируется байт (`encoding` в `net/url`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Path,
    Host,
    Zone,
    UserPassword,
    Fragment,
}

/// `shouldEscape`.
fn should_escape(c: u8, mode: Mode) -> bool {
    if c.is_ascii_alphanumeric() {
        return false;
    }
    if matches!(mode, Mode::Host | Mode::Zone)
        && matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'['
                | b']'
                | b'<'
                | b'>'
                | b'"'
        )
    {
        return false;
    }
    match c {
        b'-' | b'_' | b'.' | b'~' => return false,
        b'$' | b'&' | b'+' | b',' | b'/' | b':' | b';' | b'=' | b'?' | b'@' => match mode {
            Mode::Path => return c == b'?',
            Mode::UserPassword => return matches!(c, b'@' | b'/' | b'?' | b':'),
            Mode::Fragment => return false,
            Mode::Host | Mode::Zone => {}
        },
        _ => {}
    }
    !(mode == Mode::Fragment && matches!(c, b'!' | b'(' | b')' | b'*'))
}

fn unhex(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => c - b'A' + 10,
    }
}

/// `unescape` (без режима запроса: `+` остаётся `+`).
fn unescape_mode(s: &[u8], mode: Mode) -> Result<Vec<u8>, String> {
    let quote = |b: &[u8]| format!("{:?}", String::from_utf8_lossy(b));
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'%' => {
                if i + 2 >= s.len()
                    || !s[i + 1].is_ascii_hexdigit()
                    || !s[i + 2].is_ascii_hexdigit()
                {
                    let tail = &s[i..s.len().min(i + 3)];
                    return Err(format!("invalid URL escape {}", quote(tail)));
                }
                if mode == Mode::Host && unhex(s[i + 1]) < 8 && &s[i..i + 3] != b"%25" {
                    return Err(format!("invalid URL escape {}", quote(&s[i..i + 3])));
                }
                if mode == Mode::Zone {
                    let v = unhex(s[i + 1]) << 4 | unhex(s[i + 2]);
                    if &s[i..i + 3] != b"%25" && v != b' ' && should_escape(v, Mode::Host) {
                        return Err(format!("invalid URL escape {}", quote(&s[i..i + 3])));
                    }
                }
                i += 3;
            }
            c => {
                if matches!(mode, Mode::Host | Mode::Zone) && c < 0x80 && should_escape(c, mode) {
                    return Err(format!(
                        "invalid character {} in host name",
                        quote(&s[i..=i])
                    ));
                }
                i += 1;
            }
        }
    }
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' {
            out.push(unhex(s[i + 1]) << 4 | unhex(s[i + 2]));
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// `escape` (без режима запроса).
fn escape_mode(s: &[u8], mode: Mode) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &c in s {
        if should_escape(c, mode) {
            out.push('%');
            out.push(HEX[usize::from(c >> 4)] as char);
            out.push(HEX[usize::from(c & 15)] as char);
        } else {
            out.push(c as char);
        }
    }
    out
}

/// `validEncoded`.
fn valid_encoded(s: &[u8], mode: Mode) -> bool {
    s.iter().all(|&c| {
        matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'['
                | b']'
                | b'%'
        ) || !should_escape(c, mode)
    })
}

/// `validOptionalPort`.
fn valid_optional_port(port: &[u8]) -> bool {
    match port.split_first() {
        None => true,
        Some((b':', digits)) => digits.iter().all(u8::is_ascii_digit),
        Some(_) => false,
    }
}

/// Адрес, разобранный как `url.Parse` (`*url.URL`). Раскодированные части —
/// байтами: `%FF` даёт байт, который не UTF-8. Сверено таблицей Go
/// (`tests/urls.rs`). Отличие: у негодного IPv6 в скобках текст ошибки
/// кончается на `ParseAddr("…")`, без причины, которую добавляет `netip`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    pub opaque: String,
    /// Имя и пароль (`None` — пароля нет совсем).
    pub user: Option<(Vec<u8>, Option<Vec<u8>>)>,
    pub host: Vec<u8>,
    pub path: Vec<u8>,
    pub raw_path: String,
    pub raw_query: String,
    pub fragment: Vec<u8>,
    pub raw_fragment: String,
    pub force_query: bool,
    pub omit_host: bool,
}

impl Url {
    /// `url.Parse`; ошибка — текст причины без обёртки `parse "…": `.
    pub fn parse(raw: &str) -> Result<Url, String> {
        let (rest, frag) = raw
            .split_once('#')
            .map_or((raw, None), |(a, b)| (a, Some(b)));
        let mut u = parse_without_fragment(rest)?;
        if let Some(frag) = frag.filter(|f| !f.is_empty()) {
            let f = unescape_mode(frag.as_bytes(), Mode::Fragment)?;
            u.raw_fragment = if escape_mode(&f, Mode::Fragment) == frag {
                String::new()
            } else {
                frag.to_owned()
            };
            u.fragment = f;
        }
        Ok(u)
    }

    /// `EscapedPath`.
    pub fn escaped_path(&self) -> String {
        if !self.raw_path.is_empty()
            && valid_encoded(self.raw_path.as_bytes(), Mode::Path)
            && unescape_mode(self.raw_path.as_bytes(), Mode::Path).is_ok_and(|p| p == self.path)
        {
            return self.raw_path.clone();
        }
        if self.path == b"*" {
            return "*".into();
        }
        escape_mode(&self.path, Mode::Path)
    }

    /// `EscapedFragment`.
    pub fn escaped_fragment(&self) -> String {
        if !self.raw_fragment.is_empty()
            && valid_encoded(self.raw_fragment.as_bytes(), Mode::Fragment)
            && unescape_mode(self.raw_fragment.as_bytes(), Mode::Fragment)
                .is_ok_and(|f| f == self.fragment)
        {
            return self.raw_fragment.clone();
        }
        escape_mode(&self.fragment, Mode::Fragment)
    }
}

impl std::fmt::Display for Url {
    /// `URL.String`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut buf = String::new();
        if !self.scheme.is_empty() {
            buf.push_str(&self.scheme);
            buf.push(':');
        }
        if !self.opaque.is_empty() {
            buf.push_str(&self.opaque);
        } else {
            if (!self.scheme.is_empty() || !self.host.is_empty() || self.user.is_some())
                && !(self.omit_host && self.host.is_empty() && self.user.is_none())
            {
                if !self.host.is_empty() || !self.path.is_empty() || self.user.is_some() {
                    buf.push_str("//");
                }
                if let Some((name, password)) = &self.user {
                    buf.push_str(&escape_mode(name, Mode::UserPassword));
                    if let Some(p) = password {
                        buf.push(':');
                        buf.push_str(&escape_mode(p, Mode::UserPassword));
                    }
                    buf.push('@');
                }
                if !self.host.is_empty() {
                    buf.push_str(&escape_mode(&self.host, Mode::Host));
                }
            }
            let path = self.escaped_path();
            if !path.is_empty() && !path.starts_with('/') && !self.host.is_empty() {
                buf.push('/');
            }
            if buf.is_empty() && path.split('/').next().unwrap_or("").contains(':') {
                buf.push_str("./");
            }
            buf.push_str(&path);
        }
        if self.force_query || !self.raw_query.is_empty() {
            buf.push('?');
            buf.push_str(&self.raw_query);
        }
        if !self.fragment.is_empty() {
            buf.push('#');
            buf.push_str(&self.escaped_fragment());
        }
        f.write_str(&buf)
    }
}

/// `parse(rawURL, false)`.
fn parse_without_fragment(raw: &str) -> Result<Url, String> {
    if raw.bytes().any(|b| b < b' ' || b == 0x7f) {
        return Err("net/url: invalid control character in URL".into());
    }
    let mut u = Url::default();
    if raw == "*" {
        u.path = b"*".to_vec();
        return Ok(u);
    }
    let mut rest = raw;
    for (i, c) in raw.bytes().enumerate() {
        match c {
            b'a'..=b'z' | b'A'..=b'Z' => {}
            b'0'..=b'9' | b'+' | b'-' | b'.' if i > 0 => {}
            b':' if i == 0 => return Err("missing protocol scheme".into()),
            b':' => {
                u.scheme = raw[..i].to_ascii_lowercase();
                rest = &raw[i + 1..];
                break;
            }
            _ => break,
        }
    }
    let rest = if rest.ends_with('?') && rest.matches('?').count() == 1 {
        u.force_query = true;
        &rest[..rest.len() - 1]
    } else {
        let (r, q) = rest.split_once('?').unwrap_or((rest, ""));
        u.raw_query = q.to_owned();
        r
    };
    if !rest.starts_with('/') {
        if !u.scheme.is_empty() {
            u.opaque = rest.to_owned();
            return Ok(u);
        }
        if rest.split('/').next().unwrap_or("").contains(':') {
            return Err("first path segment in URL cannot contain colon".into());
        }
    }
    let mut rest = rest;
    if (!u.scheme.is_empty() || !rest.starts_with("///")) && rest.starts_with("//") {
        let authority = &rest[2..];
        let (authority, tail) = match authority.find('/') {
            Some(i) => (&authority[..i], &authority[i..]),
            None => (authority, ""),
        };
        rest = tail;
        let (user, host) = parse_authority(&u.scheme, authority)?;
        u.user = user;
        u.host = host;
    } else if !u.scheme.is_empty() && rest.starts_with('/') {
        u.omit_host = true;
    }
    let path = unescape_mode(rest.as_bytes(), Mode::Path)?;
    u.raw_path = if escape_mode(&path, Mode::Path) == rest {
        String::new()
    } else {
        rest.to_owned()
    };
    u.path = path;
    Ok(u)
}

type UserInfo = Option<(Vec<u8>, Option<Vec<u8>>)>;

/// `parseAuthority`.
fn parse_authority(scheme: &str, authority: &str) -> Result<(UserInfo, Vec<u8>), String> {
    let at = authority.rfind('@');
    let host = parse_host(scheme, at.map_or(authority, |i| &authority[i + 1..]))?;
    let Some(i) = at else {
        return Ok((None, host));
    };
    let userinfo = &authority[..i];
    let valid = userinfo.chars().all(|r| {
        r.is_ascii_alphanumeric()
            || matches!(
                r,
                '-' | '.'
                    | '_'
                    | ':'
                    | '~'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
                    | '%'
                    | '@'
            )
    });
    if !valid {
        return Err("net/url: invalid userinfo".into());
    }
    let user = match userinfo.split_once(':') {
        None => (
            unescape_mode(userinfo.as_bytes(), Mode::UserPassword)?,
            None,
        ),
        Some((name, password)) => (
            unescape_mode(name.as_bytes(), Mode::UserPassword)?,
            Some(unescape_mode(password.as_bytes(), Mode::UserPassword)?),
        ),
    };
    Ok((Some(user), host))
}

/// `parseHost` (с `urlstrictcolons=1`, как по умолчанию в Go 1.26).
fn parse_host(scheme: &str, host: &str) -> Result<Vec<u8>, String> {
    match host.rfind('[') {
        Some(i) if i > 0 => return Err("invalid IP-literal".into()),
        Some(_) => {
            let Some(close) = host.rfind(']') else {
                return Err("missing ']' in host".into());
            };
            let colon_port = &host[close + 1..];
            if !valid_optional_port(colon_port.as_bytes()) {
                return Err(format!("invalid port {colon_port:?} after host"));
            }
            let port = unescape_mode(colon_port.as_bytes(), Mode::Host)?;
            let name = &host[1..close];
            let unescaped = match name.find("%25") {
                Some(z) => {
                    let mut h = unescape_mode(&name.as_bytes()[..z], Mode::Host)?;
                    h.extend(unescape_mode(&name.as_bytes()[z..], Mode::Zone)?);
                    h
                }
                None => unescape_mode(name.as_bytes(), Mode::Host)?,
            };
            let text = String::from_utf8_lossy(&unescaped);
            let (addr, zone) = text
                .split_once('%')
                .map_or((&*text, None), |(a, z)| (a, Some(z)));
            if addr.parse::<std::net::Ipv4Addr>().is_ok() && zone.is_none() {
                return Err("invalid IP-literal".into());
            }
            if addr.parse::<std::net::Ipv6Addr>().is_err() || zone == Some("") {
                return Err(format!("invalid host: ParseAddr({text:?})"));
            }
            let mut out = b"[".to_vec();
            out.extend(unescaped);
            out.push(b']');
            out.extend(port);
            return Ok(out);
        }
        None => {}
    }
    if let Some(i) = host.find(':') {
        let last = host.rfind(':').unwrap_or(i);
        let i = if last != i && (scheme == "postgresql" || scheme == "postgres") {
            last
        } else {
            i
        };
        let colon_port = &host[i..];
        if !valid_optional_port(colon_port.as_bytes()) {
            return Err(format!("invalid port {colon_port:?} after host"));
        }
    }
    unescape_mode(host.as_bytes(), Mode::Host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_semantics_match_go() {
        let v = parse_query("a=1&a=2&b=%zz&c;d=3&&e&f=x+y%20z&=g");
        assert_eq!(v.all("a"), [b"1".to_vec(), b"2".to_vec()]);
        assert!(!v.has("b"));
        assert!(!v.has("c;d"));
        assert_eq!(v.get("e"), "");
        assert!(v.has("e"));
        assert_eq!(v.get("f"), "x y z");
        assert_eq!(v.get(""), "g");
        assert_eq!(
            query_escape("Матрица 1/2 ~ok".as_bytes()),
            "%D0%9C%D0%B0%D1%82%D1%80%D0%B8%D1%86%D0%B0+1%2F2+~ok"
        );
        assert!(parse_url_query("magnet:?xt=1#%zz").is_none());
        assert!(parse_url_query("magnet:?xt=1\x01").is_none());
        assert_eq!(
            parse_url_query("magnet:?dn=%FF#x").unwrap().first("dn"),
            Some(&[0xFFu8][..])
        );
    }
}
