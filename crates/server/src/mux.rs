//! Выбор обработчика — как у `http.ServeMux` (Go 1.22+) в `Server.Handler()`
//! jacred-go.
//!
//! Путь чистится (`cleanPath`: `//`, `.` и `..`), и на неканонический путь
//! ответ — 307 на канонический. Путь `/tree`, у которого своего шаблона нет, а
//! у `/tree/` есть, — 307 на `/tree/`. Шаблоны сравниваются по сегментам
//! экранированного пути (`EscapedPath`), каждый сегмент раскодирован отдельно:
//! `%2F` внутри сегмента — не разделитель. Обработчики получают путь целиком
//! раскодированным, как `r.URL.Path`.

/// Точные шаблоны Go (кроме `/cron/<трекер>/<операция>`). Здесь и те, чьих
/// обработчиков ещё нет: от набора шаблонов зависит, на что отвечать 307.
const EXACT: &[&str] = &[
    "/stats",
    "/settings",
    "/trackers",
    "/opensearch.xml",
    "/health",
    "/health/background-jobs",
    "/version",
    "/lastupdatedb",
    "/api/v1.0/conf",
    "/api/v1.0/torrents",
    "/api/v1.0/qualitys",
    "/torznab/api",
    "/api/v1/indexer",
    "/api/v1/search",
    "/stats/meta",
    "/stats/trackers",
    "/stats/torrents",
    "/sync/conf",
    "/sync/fdb",
    "/sync/fdb/torrents",
    "/sync/torrents",
    "/sync/tracks",
    "/sync/tracks/check",
    "/jsondb/save",
    "/dev/findcorrupt",
    "/dev/restorebucket",
    "/dev/updatesize",
    "/dev/updatesearchname",
    "/dev/removenullvalues",
    "/dev/findduplicatekeys",
    "/dev/findemptysearchfields",
    "/dev/resetchecktime",
    "/dev/updatedetails",
    "/dev/fixknabennames",
    "/dev/fixbitrunames",
    "/dev/removebucket",
    "/dev/testfetch",
    "/dev/fixemptysearchfields",
    "/dev/migrateanilibertyurls",
    "/dev/removeduplicateaniliberty",
    "/dev/fixanimelayerduplicates",
    "/dev/fixkinozalurls",
    "/dev/fixselezenurls",
    "/dev/migrateviruseprojecturls",
    "/admin/config",
    "/schedule",
    "/admin/scheduler",
    "/admin/cf-domains",
    "/admin/backup",
    "/admin/backup/restore",
    "/debug/pprof/cmdline",
    "/debug/pprof/profile",
    "/debug/pprof/symbol",
    "/debug/pprof/trace",
    "/debug/memstats",
    "/debug/freeosmem",
    "/stats/parsers",
    "/stats/refresh",
];

/// Шаблоны-поддеревья (с `/` в конце), кроме корня.
const SUBTREES: &[&str] = &[
    "/api/v2.0/indexers/",
    "/api/v1/indexer/",
    "/stats/trackers/",
    "/debug/pprof/",
];

/// Шаблон `/cron/<трекер>/<операция>`: у Go это отдельные точные шаблоны, но
/// неизвестная пара и без них даёт 404 (статика с префиксом `/cron/`).
pub(crate) const CRON: &str = "/cron/";
/// Корень `/`: страница и статика.
pub(crate) const ROOT: &str = "/";

pub(crate) enum Resolved {
    Route(&'static str),
    /// 307: экранированный путь, куда отправить (без запроса).
    Redirect(String),
}

/// `ServeMux.findHandler` для всех методов, кроме CONNECT. `raw_path` — путь
/// из строки запроса как есть, `path` — раскодированный и в нижнем регистре.
pub(crate) fn resolve(raw_path: &str, path: &str) -> Resolved {
    let escaped = escaped_path(raw_path, path);
    let cleaned = clean_path(&escaped);
    let (route, exact) = match_path(&cleaned);
    // matchOrRedirect: /tree → /tree/, если у /tree/ есть свой шаблон.
    if !exact && !cleaned.ends_with('/') && match_path(&format!("{cleaned}/")).1 {
        return Resolved::Redirect(escape(&format!("{}/", clean_path(path))));
    }
    if cleaned != escaped {
        // url.URL{Path: path}.String() экранирует уже экранированный путь
        // ещё раз: `%` становится `%25`. Так и у Go.
        return Resolved::Redirect(escape(&cleaned));
    }
    Resolved::Route(route)
}

/// Шаблон и то, точное ли совпадение (`exactMatch`: у поддерева — только путь
/// с `/` в конце и ровно его сегментами).
fn match_path(p: &str) -> (&'static str, bool) {
    let trailing = p.ends_with('/');
    let body = p.strip_prefix('/').unwrap_or(p);
    let body = body.strip_suffix('/').unwrap_or(body);
    let segs: Vec<String> = if body.is_empty() {
        Vec::new()
    } else {
        body.split('/').map(path_unescape).collect()
    };
    if !trailing && !segs.is_empty() {
        if segs.len() == 3 && segs[0] == "cron" {
            return (CRON, true);
        }
        if let Some(pat) = EXACT
            .iter()
            .find(|pat| pattern_segments(pat).eq(segs.iter()))
        {
            return (pat, true);
        }
    }
    let mut best: (&'static str, usize) = (ROOT, 0);
    for pat in SUBTREES {
        let prefix: Vec<&str> = pattern_segments(pat).collect();
        let n = prefix.len();
        if segs.len() >= n
            && prefix.iter().zip(&segs).all(|(a, b)| a == b)
            && (segs.len() > n || trailing)
            && n > best.1
        {
            best = (pat, n);
        }
    }
    let exact = trailing && segs.len() == best.1;
    (best.0, exact)
}

fn pattern_segments(pat: &str) -> impl Iterator<Item = &str> {
    pat.trim_matches('/').split('/').filter(|s| !s.is_empty())
}

/// `URL.EscapedPath` после того, как прослойка перевела `Path` в нижний
/// регистр, а `RawPath` оставила.
fn escaped_path(raw: &str, path: &str) -> String {
    if valid_encoded(raw) && unescape(raw).as_deref() == Some(path.as_bytes()) {
        raw.to_string()
    } else {
        escape(path)
    }
}

/// `cleanPath` из net/http: путь от корня, `path.Clean`, `/` в конце сохраняется.
pub(crate) fn clean_path(p: &str) -> String {
    if p.is_empty() {
        return "/".into();
    }
    let p = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{p}")
    };
    let mut np = clean_rooted(&p);
    if p.ends_with('/') && np != "/" {
        np.push('/');
    }
    np
}

/// `path.Clean` для пути от корня.
pub(crate) fn clean_rooted(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

/// `shouldEscape(c, encodePath)`.
fn should_escape(c: u8) -> bool {
    !(c.is_ascii_alphanumeric()
        || matches!(
            c,
            b'-' | b'_'
                | b'.'
                | b'~'
                | b'$'
                | b'&'
                | b'+'
                | b','
                | b'/'
                | b':'
                | b';'
                | b'='
                | b'@'
        ))
}

/// `escape(s, encodePath)`.
pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if should_escape(c) {
            out.push_str(&format!("%{c:02X}"));
        } else {
            out.push(c as char);
        }
    }
    out
}

/// `validEncoded(s, encodePath)`.
fn valid_encoded(s: &str) -> bool {
    s.bytes().all(|c| {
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
        ) || !should_escape(c)
    })
}

/// `unescape(s, encodePath)`: негодный `%`-код — `None`.
fn unescape(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// `pathUnescape`: негодный код — сегмент как есть.
fn path_unescape(seg: &str) -> String {
    match unescape(seg) {
        Some(b) => String::from_utf8_lossy(&b).into_owned(),
        None => seg.to_string(),
    }
}

/// `http.Redirect` с относительным адресом от корня: путь — `path.Clean` с
/// сохранением `/` в конце, затем `Location` с `%xx` вместо байтов не-ASCII;
/// у GET и HEAD — `Content-Type`, у GET — тело-ссылка.
pub(crate) fn redirect_response(
    is_get: bool,
    is_head: bool,
    url: &str,
    code: u16,
) -> crate::Response {
    let (path, query) = match url.find('?') {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, ""),
    };
    let mut cleaned = clean_rooted(path);
    if path.ends_with('/') && !cleaned.ends_with('/') {
        cleaned.push('/');
    }
    let url = format!("{cleaned}{query}");
    let mut r = crate::Response::new(code).with_header("Location", hex_escape_non_ascii(&url));
    if is_get || is_head {
        r.set_header("Content-Type", "text/html; charset=utf-8");
    }
    if is_get {
        let text = match code {
            301 => "Moved Permanently",
            308 => "Permanent Redirect",
            _ => "Temporary Redirect",
        };
        r.body = format!("<a href=\"{}\">{text}</a>.\n\n", html_escape(&url)).into_bytes();
    }
    r
}

/// `hexEscapeNonASCII`: `%` и шестнадцатеричный код без дополнения нулём.
fn hex_escape_non_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if c >= 0x80 {
            out.push_str(&format!("%{c:x}"));
        } else {
            out.push(c as char);
        }
    }
    out
}

/// `htmlEscape` из net/http.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(raw: &str) -> String {
        let path = String::from_utf8_lossy(&unescape(raw).unwrap()).to_lowercase();
        match resolve(raw, &path) {
            Resolved::Route(r) => r.to_string(),
            Resolved::Redirect(to) => format!("-> {to}"),
        }
    }

    #[test]
    fn routes_like_serve_mux() {
        assert_eq!(route("/"), "/");
        assert_eq!(route("/stats"), "/stats");
        assert_eq!(route("/stats/"), "/");
        assert_eq!(route("/stats/meta/"), "/");
        assert_eq!(route("/stats/trackers"), "/stats/trackers");
        assert_eq!(route("/stats/trackers/"), "/stats/trackers/");
        assert_eq!(route("/stats/trackers/rutor/new"), "/stats/trackers/");
        assert_eq!(route("/api/v2.0/indexers"), "-> /api/v2.0/indexers/");
        assert_eq!(route("/api/v2.0/indexers/x/results"), "/api/v2.0/indexers/");
        assert_eq!(route("/api/v1/indexer"), "/api/v1/indexer");
        assert_eq!(route("/debug/pprof"), "-> /debug/pprof/");
        assert_eq!(route("/img"), "/");
        assert_eq!(route("/cron/rutor/parse"), CRON);
        assert_eq!(route("/cron/rutor/parse/"), "/");
        assert_eq!(route("/cron/rutor/parse/x"), "/");
        // %2F внутри сегмента — не разделитель.
        assert_eq!(route("/stats%2Fmeta"), "/");
        assert_eq!(route("/api/v2.0/indexers%2Frutor/results"), "/");
        assert_eq!(route("/stats/%6Deta"), "/stats/meta");
        // Очистка пути.
        assert_eq!(route("//index.html"), "-> /index.html");
        assert_eq!(route("/img/../index.html"), "-> /index.html");
        assert_eq!(route("/img/ico/.."), "-> /img");
        assert_eq!(route("/a/./b/"), "-> /a/b/");
        assert_eq!(route("/%2e%2e/index.html"), "/");
        assert_eq!(route("/%2E%2E/INDEX.html"), "-> /index.html");
        assert_eq!(route("/a%20b//"), "-> /a%2520b/");
        assert_eq!(route("/stats/trackers//new"), "-> /stats/trackers/new");
    }

    #[test]
    fn redirect_like_http_redirect() {
        let r = redirect_response(true, false, "/stats?x=1&y=<2>", 307);
        assert_eq!(r.status, 307);
        assert_eq!(
            String::from_utf8(r.body).unwrap(),
            "<a href=\"/stats?x=1&amp;y=&lt;2&gt;\">Temporary Redirect</a>.\n\n"
        );
        let r = redirect_response(false, false, "/a/?q=\u{0444}\u{0400}", 307);
        assert!(r.body.is_empty());
        assert_eq!(
            r.headers,
            vec![("Location", "/a/?q=%d1%84%d0%80".to_string())]
        );
    }
}
