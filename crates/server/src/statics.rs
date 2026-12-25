//! Статические страницы (`server/static.go` jacred-go), `trackers.txt` из
//! `Data` и `/opensearch.xml`.
//!
//! Файлы `wwwroot` встроены в бинарник (`build.rs`), время изменения у них —
//! время запуска. Каталог `wwwroot` рядом с процессом, если он есть при запуске,
//! главнее встроенного: файл с диска отдаётся со своим временем изменения.
//! `http.ServeContent` перенесён целиком: условные запросы (`If-Match`,
//! `If-Unmodified-Since`, `If-None-Match`, `If-Modified-Since`, `If-Range`) и
//! диапазоны, в том числе несколько (`multipart/byteranges`).

use std::borrow::Cow;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::path::Path;
use std::time::SystemTime;

use axum::http::Method;
use ulov_filedb::GoTime;
use ulov_filedb::gostr::{equal_fold, to_lower};
use ulov_filedb::gotime::format_http_date;

use crate::{Request, Response, Server, xml_escape};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/static_files.rs"));
}

fn embedded_file(name: &str) -> Option<&'static [u8]> {
    embedded::FILES
        .binary_search_by(|(n, _)| (*n).cmp(name))
        .ok()
        .map(|i| embedded::FILES[i].1)
}

/// Время изменения файла как `time.Time`.
fn go_time(t: std::io::Result<SystemTime>) -> GoTime {
    let Ok(t) = t else {
        return ulov_filedb::gotime::ZERO;
    };
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => GoTime::from_unix(d.as_secs() as i64, i64::from(d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            GoTime::from_unix(-(d.as_secs() as i64), -i64::from(d.subsec_nanos()))
        }
    }
}

/// `isZeroTime`: нулевое время или начало эпохи Unix.
fn is_zero_time(t: GoTime) -> bool {
    t.is_zero() || t.unix_nanos() == 0
}

impl Server {
    /// `readStatic`: файл с диска (`wwwroot`), иначе встроенный.
    fn read_static(&self, name: &str) -> Option<(Cow<'static, [u8]>, GoTime)> {
        let clean = name.strip_prefix('/').unwrap_or(name);
        if clean.is_empty() || clean.contains("..") {
            return None;
        }
        if let Some(root) = self.wwwroot.get() {
            let disk = root.join(clean);
            if let Ok(md) = std::fs::metadata(&disk)
                && !md.is_dir()
                && let Ok(b) = std::fs::read(&disk)
            {
                return Some((Cow::Owned(b), go_time(md.modified())));
            }
        }
        embedded_file(clean).map(|b| (Cow::Borrowed(b), self.build_time))
    }

    /// `serveHTMLFile`.
    pub(crate) fn serve_html_file(&self, req: &Request, name: &str) -> Response {
        match self.read_static(name) {
            Some((body, mod_time)) => serve_static_bytes(req, name, &body, mod_time),
            None => Response::not_found(),
        }
    }

    /// `serveMaybeStatic`: файл, `trackers.txt`, псевдоним, иначе `index.html`
    /// для браузера, иначе 404.
    pub(crate) fn serve_maybe_static(&self, req: &Request) -> Response {
        let clean = canonical_static_path(&req.path);
        if clean.is_empty() {
            return self.serve_html_file(req, "index.html");
        }
        if equal_fold(&clean, "trackers.txt")
            && let Some(r) = self.serve_data_file(req, "trackers.txt")
        {
            return r;
        }
        if let Some((body, mod_time)) = self.read_static(&clean) {
            return serve_static_bytes(req, &clean, &body, mod_time);
        }
        if let Some(alias) = static_alias(&clean)
            && let Some((body, mod_time)) = self.read_static(alias)
        {
            return serve_static_bytes(req, alias, &body, mod_time);
        }
        if should_fallback_to_index(&req.path, &req.header("Accept"))
            && let Some((body, mod_time)) = self.read_static("index.html")
        {
            return serve_static_bytes(req, "index.html", &body, mod_time);
        }
        Response::not_found()
    }

    /// `serveDataFile`: файл из `Data` (`http.ServeFile`). Нет файла — `None`.
    fn serve_data_file(&self, req: &Request, name: &str) -> Option<Response> {
        let path = self.db.data_dir().join(name);
        let md = std::fs::metadata(&path).ok()?;
        if md.is_dir() {
            return None;
        }
        let mod_time = go_time(md.modified());
        let mut r = Response::new(200);
        set_static_headers(&mut r, name, mod_time);
        if maybe_not_modified(req, mod_time) {
            r.status = 304;
            r.remove_header("Content-Type");
            return Some(r);
        }
        if contains_dot_dot(&req.path) {
            serve_error(&mut r, "invalid URL path", 400);
            return Some(r);
        }
        match read_file(&path) {
            Ok((body, mod_time)) => Some(serve_content(req, r, &body, mod_time)),
            Err(e) => {
                let (text, code) = match e.kind() {
                    std::io::ErrorKind::NotFound => ("404 page not found", 404),
                    std::io::ErrorKind::PermissionDenied => ("403 Forbidden", 403),
                    _ => ("500 Internal Server Error", 500),
                };
                serve_error(&mut r, text, code);
                Some(r)
            }
        }
    }
}

/// Байты и время изменения открытого файла (`f.Stat()` после `Open`).
fn read_file(path: &Path) -> std::io::Result<(Vec<u8>, GoTime)> {
    let mut f = std::fs::File::open(path)?;
    let md = f.metadata()?;
    let mut body = Vec::with_capacity(md.len() as usize);
    f.read_to_end(&mut body)?;
    Ok((body, go_time(md.modified())))
}

/// `serveStaticBytes`.
fn serve_static_bytes(req: &Request, name: &str, body: &[u8], mod_time: GoTime) -> Response {
    let mut r = Response::new(200);
    set_static_headers(&mut r, name, mod_time);
    if maybe_not_modified(req, mod_time) {
        // Content-Type у 304 снимает сам net/http (suppressedHeaders304).
        r.status = 304;
        r.remove_header("Content-Type");
        return r;
    }
    if req.method == Method::HEAD {
        return r;
    }
    serve_content(req, r, body, mod_time)
}

/// `canonicalStaticPath`: `filepath.Clean("/" + path)` без `/` в начале.
fn canonical_static_path(path: &str) -> String {
    let clean = crate::mux::clean_rooted(&format!("/{path}"));
    clean.trim_start_matches('/').to_string()
}

/// `staticAlias`.
fn static_alias(clean: &str) -> Option<&'static str> {
    match to_lower(clean.trim()).as_str() {
        "manifest" | "manifest.webmanifest" | "site.webmanifest" => Some("manifest.json"),
        "index" | "index.htm" => Some("index.html"),
        _ => None,
    }
}

/// `maybeNotModified`: `If-Modified-Since` с запасом в секунду, для любого метода.
fn maybe_not_modified(req: &Request, mod_time: GoTime) -> bool {
    if mod_time.is_zero() {
        return false;
    }
    let ims = req.header("If-Modified-Since");
    let ims = ims.trim();
    if ims.is_empty() {
        return false;
    }
    match parse_http_time(ims) {
        Some(t) => mod_time.unix_nanos() <= t.unix_nanos() + 1_000_000_000,
        None => false,
    }
}

/// `filepath.Ext`.
fn ext(path: &str) -> &str {
    let tail = &path[path.rfind('/').map_or(0, |i| i + 1)..];
    tail.rfind('.').map_or("", |i| &tail[i..])
}

/// `shouldFallbackToIndex`: путь страницы приложения, а клиент примет HTML.
fn should_fallback_to_index(path: &str, accept: &str) -> bool {
    if path == "/" {
        return true;
    }
    let lp = to_lower(path.trim());
    if ["/api/", "/cron/", "/sync/", "/dev/", "/jsondb/", "/stats/"]
        .iter()
        .any(|p| lp.starts_with(p))
    {
        return false;
    }
    if !ext(&lp).is_empty() {
        return false;
    }
    let accept = to_lower(accept);
    accept.is_empty() || accept.contains("text/html") || accept.contains("*/*")
}

/// Типы по расширению: встроенная таблица `mime` Go, `.woff` и `.woff2` из
/// `static.go` и типы из `/etc/mime.types` машины, где снят эталон, для
/// расширений, которые бывают у веб-страниц. У Go таблица зависит от системы.
fn mime_type(ext: &str) -> Option<&'static str> {
    Some(match ext {
        ".apng" => "image/apng",
        ".avif" => "image/avif",
        ".bmp" => "image/bmp",
        ".css" => "text/css; charset=utf-8",
        ".csv" => "text/csv; charset=utf-8",
        ".gif" => "image/gif",
        ".gz" => "application/gzip",
        ".htm" | ".html" => "text/html; charset=utf-8",
        ".ico" => "image/vnd.microsoft.icon",
        ".jpeg" | ".jpg" => "image/jpeg",
        ".js" | ".mjs" => "text/javascript; charset=utf-8",
        ".json" => "application/json",
        ".md" => "text/markdown; charset=utf-8",
        ".mp3" => "audio/mpeg",
        ".mp4" => "video/mp4",
        ".pdf" => "application/pdf",
        ".png" => "image/png",
        ".svg" => "image/svg+xml",
        ".torrent" => "application/x-bittorrent",
        ".ttf" => "font/ttf",
        ".txt" => "text/plain; charset=utf-8",
        ".wasm" => "application/wasm",
        ".webp" => "image/webp",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        ".xml" => "text/xml; charset=utf-8",
        ".zip" => "application/zip",
        _ => return None,
    })
}

/// `setStaticHeaders`.
fn set_static_headers(r: &mut Response, name: &str, mod_time: GoTime) {
    let ext = to_lower(ext(name));
    if let Some(ct) = mime_type(&ext) {
        let mut ct = ct.to_string();
        if (ext == ".json" || ext == ".webmanifest") && !to_lower(&ct).contains("charset=") {
            ct.push_str("; charset=utf-8");
        }
        r.set_header("Content-Type", ct);
    }
    match ext.as_str() {
        ".html" => {
            r.set_header("Cache-Control", "no-cache, no-store, must-revalidate");
            r.set_header("Pragma", "no-cache");
            r.set_header("Expires", "0");
        }
        ".json" | ".webmanifest" => r.set_header("Cache-Control", "public, max-age=300"),
        ".js" | ".css" => {
            let cc = if to_lower(name).starts_with("assets/") {
                "no-cache"
            } else {
                "public, max-age=86400"
            };
            r.set_header("Cache-Control", cc);
        }
        ".png" | ".jpg" | ".jpeg" | ".gif" | ".svg" | ".ico" | ".woff" | ".woff2" | ".ttf" => {
            r.set_header("Cache-Control", "public, max-age=86400");
        }
        _ => r.set_header("Cache-Control", "public, max-age=300"),
    }
    r.set_header("Vary", "Accept-Encoding");
    r.set_header("X-Content-Type-Options", "nosniff");
    if !mod_time.is_zero() {
        r.set_header("Last-Modified", format_http_date(mod_time));
    }
}

/// `containsDotDot`: элемент `..` между `/` или `\`.
fn contains_dot_dot(v: &str) -> bool {
    v.contains("..") && v.split(['/', '\\']).any(|e| e == "..")
}

/// `serveError`: без заголовков кэша и `Last-Modified`, затем `http.Error`.
fn serve_error(r: &mut Response, text: &str, code: u16) {
    for h in [
        "Cache-Control",
        "Content-Encoding",
        "Etag",
        "Last-Modified",
        "Content-Length",
    ] {
        r.remove_header(h);
    }
    r.set_header("Content-Type", "text/plain; charset=utf-8");
    r.set_header("X-Content-Type-Options", "nosniff");
    r.status = code;
    r.body = format!("{text}\n").into_bytes();
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cond {
    None,
    True,
    False,
}

fn is_get_or_head(req: &Request) -> bool {
    req.method == Method::GET || req.method == Method::HEAD
}

/// `textproto.TrimString`: пробелы и `\t\r\n` ASCII по краям.
fn trim_ascii(s: &str) -> &str {
    s.trim_matches([' ', '\t', '\r', '\n'])
}

/// `scanETag`: метка (`"…"` или `W/"…"`) и остаток; не метка — пусто.
fn scan_etag(s: &str) -> (&str, &str) {
    let s = trim_ascii(s);
    let start = if s.starts_with("W/") { 2 } else { 0 };
    let b = s.as_bytes();
    if b.len() - start < 2 || b[start] != b'"' {
        return ("", "");
    }
    for i in start + 1..b.len() {
        match b[i] {
            0x21 | 0x23..=0x7E | 0x80..=0xFF => {}
            b'"' => return (&s[..=i], &s[i + 1..]),
            _ => return ("", ""),
        }
    }
    ("", "")
}

/// `checkIfMatch`. Своих меток (`ETag`) у ответов нет, так что совпадает
/// только `*`.
fn check_if_match(req: &Request) -> Cond {
    let im = req.header("If-Match");
    if im.is_empty() {
        return Cond::None;
    }
    let mut im = im.as_str();
    loop {
        im = trim_ascii(im);
        if im.is_empty() {
            break;
        }
        if let Some(rest) = im.strip_prefix(',') {
            im = rest;
            continue;
        }
        if im.starts_with('*') {
            return Cond::True;
        }
        let (etag, remain) = scan_etag(im);
        if etag.is_empty() {
            break;
        }
        im = remain;
    }
    Cond::False
}

/// `checkIfNoneMatch`.
fn check_if_none_match(req: &Request) -> Cond {
    let inm = req.header("If-None-Match");
    if inm.is_empty() {
        return Cond::None;
    }
    let mut buf = inm.as_str();
    loop {
        buf = trim_ascii(buf);
        if buf.is_empty() {
            break;
        }
        if let Some(rest) = buf.strip_prefix(',') {
            buf = rest;
            continue;
        }
        if buf.starts_with('*') {
            return Cond::False;
        }
        let (etag, remain) = scan_etag(buf);
        if etag.is_empty() {
            break;
        }
        buf = remain;
    }
    Cond::True
}

/// Секунды времени изменения (`Truncate(time.Second)`).
fn unix_secs(t: GoTime) -> i64 {
    t.unix_nanos().div_euclid(1_000_000_000) as i64
}

/// `checkIfUnmodifiedSince`.
fn check_if_unmodified_since(req: &Request, mod_time: GoTime) -> Cond {
    let ius = req.header("If-Unmodified-Since");
    if ius.is_empty() || is_zero_time(mod_time) {
        return Cond::None;
    }
    match parse_http_time(&ius) {
        Some(t) if i128::from(unix_secs(mod_time)) * 1_000_000_000 <= t.unix_nanos() => Cond::True,
        Some(_) => Cond::False,
        None => Cond::None,
    }
}

/// `checkIfModifiedSince`.
fn check_if_modified_since(req: &Request, mod_time: GoTime) -> Cond {
    if !is_get_or_head(req) {
        return Cond::None;
    }
    let ims = req.header("If-Modified-Since");
    if ims.is_empty() || is_zero_time(mod_time) {
        return Cond::None;
    }
    match parse_http_time(&ims) {
        Some(t) if i128::from(unix_secs(mod_time)) * 1_000_000_000 <= t.unix_nanos() => Cond::False,
        Some(_) => Cond::True,
        None => Cond::None,
    }
}

/// `checkIfRange`: метка не совпадает никогда, дата — с точностью до секунды.
fn check_if_range(req: &Request, mod_time: GoTime) -> Cond {
    if !is_get_or_head(req) {
        return Cond::None;
    }
    let ir = req.header("If-Range");
    if ir.is_empty() {
        return Cond::None;
    }
    if !scan_etag(&ir).0.is_empty() || mod_time.is_zero() {
        return Cond::False;
    }
    match parse_http_time(&ir) {
        Some(t) if t.unix_nanos().div_euclid(1_000_000_000) as i64 == unix_secs(mod_time) => {
            Cond::True
        }
        _ => Cond::False,
    }
}

/// Итог `checkPreconditions`: готовый код или заголовок `Range`.
enum Pre {
    Done(u16),
    Range(String),
}

fn check_preconditions(req: &Request, mod_time: GoTime) -> Pre {
    let mut ch = check_if_match(req);
    if ch == Cond::None {
        ch = check_if_unmodified_since(req, mod_time);
    }
    if ch == Cond::False {
        return Pre::Done(412);
    }
    match check_if_none_match(req) {
        Cond::False => return Pre::Done(if is_get_or_head(req) { 304 } else { 412 }),
        Cond::None if check_if_modified_since(req, mod_time) == Cond::False => {
            return Pre::Done(304);
        }
        _ => {}
    }
    let mut range = req.header("Range");
    if !range.is_empty() && check_if_range(req, mod_time) == Cond::False {
        range.clear();
    }
    Pre::Range(range)
}

#[derive(Debug, PartialEq, Eq)]
enum RangeError {
    Invalid,
    NoOverlap,
}

/// `strconv.ParseInt(s, 10, 64)`.
fn parse_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `parseRange`: (начало, длина) каждого диапазона.
fn parse_range(s: &str, size: i64) -> Result<Vec<(i64, i64)>, RangeError> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let Some(spec) = s.strip_prefix("bytes=") else {
        return Err(RangeError::Invalid);
    };
    let mut ranges = Vec::new();
    let mut no_overlap = false;
    for ra in spec.split(',') {
        let ra = trim_ascii(ra);
        if ra.is_empty() {
            continue;
        }
        let Some((start, end)) = ra.split_once('-') else {
            return Err(RangeError::Invalid);
        };
        let (start, end) = (trim_ascii(start), trim_ascii(end));
        if start.is_empty() {
            if end.is_empty() || end.starts_with('-') {
                return Err(RangeError::Invalid);
            }
            let i = match parse_int(end) {
                Some(i) if i >= 0 => i.min(size),
                _ => return Err(RangeError::Invalid),
            };
            ranges.push((size - i, i));
        } else {
            let i = match parse_int(start) {
                Some(i) if i >= 0 => i,
                _ => return Err(RangeError::Invalid),
            };
            if i >= size {
                no_overlap = true;
                continue;
            }
            let length = if end.is_empty() {
                size - i
            } else {
                match parse_int(end) {
                    Some(e) if i <= e => e.min(size - 1) - i + 1,
                    _ => return Err(RangeError::Invalid),
                }
            };
            ranges.push((i, length));
        }
    }
    if no_overlap && ranges.is_empty() {
        return Err(RangeError::NoOverlap);
    }
    Ok(ranges)
}

fn content_range(start: i64, length: i64, size: i64) -> String {
    format!("bytes {start}-{}/{size}", start + length - 1)
}

/// `randomBoundary`: 30 случайных байтов в шестнадцатеричном виде.
fn random_boundary() -> String {
    let mut out = String::with_capacity(60);
    let state = std::collections::hash_map::RandomState::new();
    for i in 0u64..4 {
        let mut h = state.build_hasher();
        h.write_u64(i);
        for b in &h.finish().to_le_bytes()[..if i == 3 { 6 } else { 8 }] {
            out.push_str(&format!("{b:02x}"));
        }
    }
    out
}

/// `serveContent`: заголовки уже стоят (`setStaticHeaders`).
fn serve_content(req: &Request, mut r: Response, body: &[u8], mod_time: GoTime) -> Response {
    if !is_zero_time(mod_time) {
        r.set_header("Last-Modified", format_http_date(mod_time));
    }
    let range = match check_preconditions(req, mod_time) {
        Pre::Done(code) => {
            if code == 304 {
                // writeNotModified и suppressedHeaders304.
                for h in ["Content-Type", "Content-Length", "Content-Encoding"] {
                    r.remove_header(h);
                }
            }
            r.status = code;
            return r;
        }
        Pre::Range(range) => range,
    };
    let ctype = match r.header_value("Content-Type") {
        Some(ct) => ct.to_string(),
        None => {
            let ct = detect_content_type(&body[..body.len().min(512)]);
            r.set_header("Content-Type", ct);
            ct.to_string()
        }
    };
    let size = body.len() as i64;
    let mut ranges = match parse_range(&range, size) {
        Ok(r) => r,
        Err(RangeError::NoOverlap) if size == 0 => Vec::new(),
        Err(e) => {
            if e == RangeError::NoOverlap {
                r.set_header("Content-Range", format!("bytes */{size}"));
                serve_error(&mut r, "invalid range: failed to overlap", 416);
            } else {
                serve_error(&mut r, "invalid range", 416);
            }
            return r;
        }
    };
    if ranges.iter().map(|x| x.1).sum::<i64>() > size {
        ranges.clear();
    }
    let send: Vec<u8> = match ranges.len() {
        0 => body.to_vec(),
        1 => {
            let (start, length) = ranges[0];
            r.status = 206;
            r.set_header("Content-Range", content_range(start, length, size));
            body[start as usize..(start + length) as usize].to_vec()
        }
        _ => {
            let boundary = random_boundary();
            r.status = 206;
            r.set_header(
                "Content-Type",
                format!("multipart/byteranges; boundary={boundary}"),
            );
            let mut out = Vec::new();
            for (i, &(start, length)) in ranges.iter().enumerate() {
                let lead = if i == 0 { "" } else { "\r\n" };
                out.extend_from_slice(
                    format!(
                        "{lead}--{boundary}\r\nContent-Range: {}\r\nContent-Type: {ctype}\r\n\r\n",
                        content_range(start, length, size)
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(&body[start as usize..(start + length) as usize]);
            }
            out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            out
        }
    };
    r.set_header("Accept-Ranges", "bytes");
    r.set_header("Content-Length", send.len().to_string());
    if req.method != Method::HEAD {
        r.body = send;
    }
    r
}

/// `http.DetectContentType` для файла без известного расширения — только
/// частые подписи: HTML, XML, PDF, картинки, шрифты, архивы, BOM; прочее —
/// текст, если в начале нет управляющих байтов, иначе `application/octet-stream`.
fn detect_content_type(data: &[u8]) -> &'static str {
    let ws = data
        .iter()
        .position(|b| !matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' '))
        .unwrap_or(data.len());
    let text = &data[ws..];
    const HTML: &[&str] = &[
        "<!DOCTYPE HTML",
        "<HTML",
        "<HEAD",
        "<SCRIPT",
        "<IFRAME",
        "<H1",
        "<DIV",
        "<FONT",
        "<TABLE",
        "<A",
        "<STYLE",
        "<TITLE",
        "<B",
        "<BODY",
        "<BR",
        "<P",
        "<!--",
    ];
    for sig in HTML {
        let n = sig.len();
        if text.len() > n
            && text[..n].eq_ignore_ascii_case(sig.as_bytes())
            && matches!(text[n], b' ' | b'>')
        {
            return "text/html; charset=utf-8";
        }
    }
    if text.starts_with(b"<?xml") {
        return "text/xml; charset=utf-8";
    }
    let starts = |sig: &[u8]| data.starts_with(sig);
    if starts(b"%PDF-") {
        "application/pdf"
    } else if starts(b"%!PS-Adobe-") {
        "application/postscript"
    } else if starts(b"\xFE\xFF") {
        "text/plain; charset=utf-16be"
    } else if starts(b"\xFF\xFE") {
        "text/plain; charset=utf-16le"
    } else if starts(b"\xEF\xBB\xBF") {
        "text/plain; charset=utf-8"
    } else if starts(b"\x00\x00\x01\x00") || starts(b"\x00\x00\x02\x00") {
        "image/x-icon"
    } else if starts(b"BM") {
        "image/bmp"
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        "image/gif"
    } else if starts(b"\x89PNG\x0D\x0A\x1A\x0A") {
        "image/png"
    } else if starts(b"\xFF\xD8\xFF") {
        "image/jpeg"
    } else if data.len() >= 14 && &data[..4] == b"RIFF" && &data[8..14] == b"WEBPVP" {
        "image/webp"
    } else if starts(b"wOFF") {
        "font/woff"
    } else if starts(b"wOF2") {
        "font/woff2"
    } else if starts(b"\x00\x01\x00\x00") {
        "font/ttf"
    } else if starts(b"OTTO") {
        "font/otf"
    } else if starts(b"\x1F\x8B\x08") {
        "application/x-gzip"
    } else if starts(b"PK\x03\x04") {
        "application/zip"
    } else if starts(b"\x00asm") {
        "application/wasm"
    } else if data
        .iter()
        .any(|&b| matches!(b, 0x00..=0x08 | 0x0B | 0x0E..=0x1A | 0x1C..=0x1F))
    {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    }
}

/// `http.ParseTime`: `http.TimeFormat`, RFC 850 и ANSI C, как `time.Parse`.
pub(crate) fn parse_http_time(s: &str) -> Option<GoTime> {
    const LAYOUTS: [&[Tok]; 3] = [
        // Mon, 02 Jan 2006 15:04:05 GMT
        &[
            Tok::WeekDay,
            Tok::Lit(", "),
            Tok::Day2,
            Tok::Lit(" "),
            Tok::Month,
            Tok::Lit(" "),
            Tok::Year4,
            Tok::Lit(" "),
            Tok::Hour,
            Tok::Lit(":"),
            Tok::Min,
            Tok::Lit(":"),
            Tok::Sec,
            Tok::Lit(" GMT"),
        ],
        // Monday, 02-Jan-06 15:04:05 MST
        &[
            Tok::LongWeekDay,
            Tok::Lit(", "),
            Tok::Day2,
            Tok::Lit("-"),
            Tok::Month,
            Tok::Lit("-"),
            Tok::Year2,
            Tok::Lit(" "),
            Tok::Hour,
            Tok::Lit(":"),
            Tok::Min,
            Tok::Lit(":"),
            Tok::Sec,
            Tok::Lit(" "),
            Tok::Zone,
        ],
        // Mon Jan _2 15:04:05 2006
        &[
            Tok::WeekDay,
            Tok::Lit(" "),
            Tok::Month,
            Tok::Lit(" "),
            Tok::UnderDay,
            Tok::Lit(" "),
            Tok::Hour,
            Tok::Lit(":"),
            Tok::Min,
            Tok::Lit(":"),
            Tok::Sec,
            Tok::Lit(" "),
            Tok::Year4,
        ],
    ];
    LAYOUTS.iter().find_map(|l| parse_layout(l, s))
}

#[derive(Clone, Copy)]
enum Tok {
    Lit(&'static str),
    WeekDay,
    LongWeekDay,
    Month,
    Day2,
    UnderDay,
    Year4,
    Year2,
    Hour,
    Min,
    Sec,
    Zone,
}

const SHORT_DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const LONG_DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `lookup`: имя из таблицы без учёта регистра.
fn lookup<'a>(tab: &[&str], v: &'a str) -> Option<(usize, &'a str)> {
    tab.iter().enumerate().find_map(|(i, name)| {
        let n = name.len();
        (v.len() >= n && v.as_bytes()[..n].eq_ignore_ascii_case(name.as_bytes()))
            .then(|| (i, &v[n..]))
    })
}

/// `getnum`: одна или две цифры (`fixed` — ровно две).
fn getnum(v: &str, fixed: bool) -> Option<(i64, &str)> {
    let b = v.as_bytes();
    if !b.first()?.is_ascii_digit() {
        return None;
    }
    if b.len() < 2 || !b[1].is_ascii_digit() {
        if fixed {
            return None;
        }
        return Some((i64::from(b[0] - b'0'), &v[1..]));
    }
    Some((
        i64::from(b[0] - b'0') * 10 + i64::from(b[1] - b'0'),
        &v[2..],
    ))
}

/// Внутренний `atoi` пакета time: знак и цифры до конца.
fn time_atoi(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `skip`: пробел в макете съедает все пробелы значения.
fn skip<'a>(mut v: &'a str, mut prefix: &str) -> Option<&'a str> {
    while let Some(&p) = prefix.as_bytes().first() {
        if p == b' ' {
            if !v.is_empty() && !v.starts_with(' ') {
                return None;
            }
            prefix = prefix.trim_start_matches(' ');
            v = v.trim_start_matches(' ');
            continue;
        }
        if v.as_bytes().first() != Some(&p) {
            return None;
        }
        v = &v[1..];
        prefix = &prefix[1..];
    }
    Some(v)
}

/// Длина имени зоны (`parseTimeZone`).
fn time_zone_len(v: &str) -> Option<usize> {
    let b = v.as_bytes();
    if b.len() < 3 {
        return None;
    }
    if b.len() >= 4 && (&b[..4] == b"ChST" || &b[..4] == b"MeST") {
        return Some(4);
    }
    if &b[..3] == b"GMT" {
        return Some(3 + signed_offset_len(&v[3..]));
    }
    if b[0] == b'+' || b[0] == b'-' {
        return Some(signed_offset_len(v)).filter(|&n| n > 0);
    }
    let upper = b
        .iter()
        .take(6)
        .take_while(|c| c.is_ascii_uppercase())
        .count();
    match upper {
        5 if b[4] == b'T' => Some(5),
        4 if b[3] == b'T' || &b[..4] == b"WITA" => Some(4),
        3 => Some(3),
        _ => None,
    }
}

/// `parseSignedOffset`: длина `±N` (N не больше 12), иначе 0.
fn signed_offset_len(v: &str) -> usize {
    let b = v.as_bytes();
    if b.is_empty() || (b[0] != b'+' && b[0] != b'-') {
        return 0;
    }
    let n = b[1..].iter().take_while(|c| c.is_ascii_digit()).count();
    if n == 0 {
        return 0;
    }
    match v[1..1 + n].parse::<u64>() {
        Ok(x) if x <= 12 => 1 + n,
        _ => 0,
    }
}

/// `time.Parse` по макету из нужных `http.ParseTime` частей. Время зоны,
/// отличной от `UTC`, Go считает временем UTC с выдуманной зоной, если это
/// не сокращение местной зоны; здесь — всегда UTC.
fn parse_layout(layout: &[Tok], s: &str) -> Option<GoTime> {
    let mut v = s;
    let (mut year, mut month, mut day) = (0i64, 0i64, 0i64);
    let (mut hour, mut min, mut sec, mut nsec) = (0i64, 0i64, 0i64, 0i64);
    for tok in layout {
        match *tok {
            Tok::Lit(p) => v = skip(v, p)?,
            Tok::WeekDay => v = lookup(&SHORT_DAYS, v)?.1,
            Tok::LongWeekDay => v = lookup(&LONG_DAYS, v)?.1,
            Tok::Month => {
                let (m, rest) = lookup(&MONTHS, v)?;
                month = m as i64 + 1;
                v = rest;
            }
            Tok::Day2 | Tok::UnderDay => {
                if matches!(tok, Tok::UnderDay) && v.starts_with(' ') {
                    v = &v[1..];
                }
                let (d, rest) = getnum(v, matches!(tok, Tok::Day2))?;
                day = d;
                v = rest;
            }
            Tok::Year4 => {
                if v.len() < 4 || !v.as_bytes()[0].is_ascii_digit() || !v.is_char_boundary(4) {
                    return None;
                }
                year = time_atoi(&v[..4])?;
                v = &v[4..];
            }
            Tok::Year2 => {
                if v.len() < 2 || !v.is_char_boundary(2) {
                    return None;
                }
                let y = time_atoi(&v[..2])?;
                year = if y >= 69 { y + 1900 } else { y + 2000 };
                v = &v[2..];
            }
            Tok::Hour => {
                let (h, rest) = getnum(v, false)?;
                if !(0..24).contains(&h) {
                    return None;
                }
                hour = h;
                v = rest;
            }
            Tok::Min => {
                let (m, rest) = getnum(v, true)?;
                if !(0..60).contains(&m) {
                    return None;
                }
                min = m;
                v = rest;
            }
            Tok::Sec => {
                let (x, rest) = getnum(v, true)?;
                if !(0..60).contains(&x) {
                    return None;
                }
                sec = x;
                v = rest;
                // Дробь секунды, которой нет в макете.
                let b = v.as_bytes();
                if b.len() >= 2 && (b[0] == b'.' || b[0] == b',') && b[1].is_ascii_digit() {
                    let n = 1 + b[1..].iter().take_while(|c| c.is_ascii_digit()).count();
                    let frac = &v[1..n];
                    let mut ns = 0i64;
                    for (k, c) in frac.bytes().take(9).enumerate() {
                        ns += i64::from(c - b'0') * 10i64.pow(8 - k as u32);
                    }
                    nsec = ns;
                    v = &v[n..];
                }
            }
            Tok::Zone => {
                if v.starts_with("UTC") {
                    v = &v[3..];
                } else {
                    let n = time_zone_len(v)?;
                    v = &v[n..];
                }
            }
        }
    }
    if !v.is_empty() {
        return None;
    }
    if day < 1 || day > ulov_filedb::gotime::month_days(year, month) {
        return None;
    }
    let midnight = ulov_filedb::gotime::utc_midnight(year, month, day);
    let secs = midnight.unix_nanos() / 1_000_000_000;
    Some(GoTime::from_unix(
        secs as i64 + hour * 3600 + min * 60 + sec,
        nsec,
    ))
}

/// `/opensearch.xml`: описание поиска для браузера, адрес — из запроса.
pub(crate) fn opensearch(req: &Request) -> Response {
    if !is_get_or_head(req) {
        return Response::new(405);
    }
    let base = request_base_url(req);
    let doc = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/">
  <ShortName>Ulov</ShortName>
  <Description>Поиск торрентов по нескольким трекерам</Description>
  <InputEncoding>UTF-8</InputEncoding>
  <Image width="32" height="32" type="image/png">{}</Image>
  <Url type="text/html" method="get" template="{}"/>
  <moz:SearchForm xmlns:moz="http://www.mozilla.org/2006/browser/search/">{}</moz:SearchForm>
</OpenSearchDescription>
"#,
        xml_escape(&format!("{base}/img/icon-32.png")),
        xml_escape(&format!("{base}/?s={{searchTerms}}")),
        xml_escape(&format!("{base}/")),
    );
    let mut r = Response::new(200)
        .with_header(
            "Content-Type",
            "application/opensearchdescription+xml; charset=utf-8",
        )
        .with_header("Cache-Control", "public, max-age=3600");
    if req.method != Method::HEAD {
        r.body = doc.into_bytes();
    }
    r
}

/// `requestBaseURL`: схема и хост, с заголовками обратного прокси.
fn request_base_url(req: &Request) -> String {
    let mut scheme = if req.tls { "https" } else { "http" }.to_string();
    let proto = req.header("X-Forwarded-Proto");
    if !proto.trim().is_empty() {
        scheme = to_lower(proto.split(',').next().unwrap_or("").trim());
    }
    let mut host = req.host.clone();
    let fwd = req.header("X-Forwarded-Host");
    if !fwd.trim().is_empty() {
        host = fwd.split(',').next().unwrap_or("").trim().to_string();
    }
    if scheme != "http" && scheme != "https" {
        scheme = "http".into();
    }
    format!("{scheme}://{host}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Option<String> {
        parse_http_time(s).map(ulov_filedb::gotime::format_rfc3339_nano)
    }

    #[test]
    fn http_dates_like_go() {
        assert_eq!(
            t("Sun, 01 Jan 2040 00:00:00 GMT").as_deref(),
            Some("2040-01-01T00:00:00Z")
        );
        assert_eq!(
            t("sun, 01 JAN 2040 00:00:00 GMT").as_deref(),
            Some("2040-01-01T00:00:00Z")
        );
        assert_eq!(
            t("Sun,   01 Jan 2040 00:00:00 GMT").as_deref(),
            Some("2040-01-01T00:00:00Z")
        );
        assert_eq!(t("Sun, 01 Jan 2040 00:00:00 UTC"), None);
        assert_eq!(t("Sun, 1 Jan 2040 00:00:00 GMT"), None);
        assert_eq!(t("Sun, 31 Feb 2040 00:00:00 GMT"), None);
        assert_eq!(t("Sun, 01 Jan 2040 24:00:00 GMT"), None);
        assert_eq!(
            t("Sun, 01 Jan 2040 7:05:09 GMT").as_deref(),
            Some("2040-01-01T07:05:09Z")
        );
        assert_eq!(
            t("Sun, 01 Jan 2040 00:00:00.25 GMT").as_deref(),
            Some("2040-01-01T00:00:00.25Z")
        );
        assert_eq!(
            t("Sunday, 01-Jan-40 00:00:00 GMT").as_deref(),
            Some("2040-01-01T00:00:00Z")
        );
        assert_eq!(
            t("Friday, 01-Jan-99 00:00:00 EST").as_deref(),
            Some("1999-01-01T00:00:00Z")
        );
        assert_eq!(
            t("Friday, 01-Jan-99 00:00:00 GMT+3").as_deref(),
            Some("1999-01-01T00:00:00Z")
        );
        assert_eq!(t("Friday, 01-Jan-99 00:00:00 Gx"), None);
        assert_eq!(
            t("Sun Jan  1 00:00:00 2040").as_deref(),
            Some("2040-01-01T00:00:00Z")
        );
        assert_eq!(
            t("Sun Jan 11 00:00:00 2040").as_deref(),
            Some("2040-01-11T00:00:00Z")
        );
        assert_eq!(t("garbage"), None);
        assert_eq!(t(""), None);
    }

    #[test]
    fn ranges_like_go() {
        assert_eq!(parse_range("bytes=0-9", 100), Ok(vec![(0, 10)]));
        assert_eq!(parse_range("bytes=-5", 100), Ok(vec![(95, 5)]));
        assert_eq!(parse_range("bytes=-0", 100), Ok(vec![(100, 0)]));
        assert_eq!(parse_range("bytes=+3-+4", 100), Ok(vec![(3, 2)]));
        assert_eq!(
            parse_range("bytes=0-1, ,5-", 100),
            Ok(vec![(0, 2), (5, 95)])
        );
        assert_eq!(parse_range("bytes=200-", 100), Err(RangeError::NoOverlap));
        assert_eq!(parse_range("bytes=200-,0-1", 100), Ok(vec![(0, 2)]));
        assert_eq!(parse_range("bytes=5-2", 100), Err(RangeError::Invalid));
        assert_eq!(parse_range("bytes=--5", 100), Err(RangeError::Invalid));
        assert_eq!(parse_range("bytes=", 100), Ok(vec![]));
        assert_eq!(parse_range("items=0-1", 100), Err(RangeError::Invalid));
    }

    #[test]
    fn sniffing_like_go() {
        let html = "text/html; charset=utf-8";
        assert_eq!(detect_content_type(b" \n<!doctype html><p>"), html);
        assert_eq!(detect_content_type(b"<P>x"), html);
        assert_eq!(detect_content_type(b"<Pre>"), "text/plain; charset=utf-8");
        assert_eq!(
            detect_content_type(b"<?xml version"),
            "text/xml; charset=utf-8"
        );
        assert_eq!(detect_content_type(b"%PDF-1.4"), "application/pdf");
        assert_eq!(detect_content_type(b"\x89PNG\r\n\x1a\n...."), "image/png");
        assert_eq!(detect_content_type(b"GIF89a.."), "image/gif");
        assert_eq!(detect_content_type(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(detect_content_type(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(detect_content_type(b"wOF2...."), "font/woff2");
        assert_eq!(detect_content_type(b"\x1f\x8b\x08\0"), "application/x-gzip");
        assert_eq!(
            detect_content_type(b"\xef\xbb\xbftext"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            detect_content_type(b"plain text\x1b"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            detect_content_type(b"\x00\x01binary"),
            "application/octet-stream"
        );
        assert_eq!(detect_content_type(b""), "text/plain; charset=utf-8");
    }

    #[test]
    fn etags_and_paths_like_go() {
        assert_eq!(scan_etag(r#" W/"x", *"#), (r#"W/"x""#, ", *"));
        assert_eq!(scan_etag("garbage"), ("", ""));
        assert!(contains_dot_dot("/../trackers.txt"));
        assert!(!contains_dot_dot("/a..b/trackers.txt"));
        assert_eq!(canonical_static_path("/img/../index.html"), "index.html");
        assert_eq!(canonical_static_path("/"), "");
        assert_eq!(ext("/img.d/file"), "");
        assert_eq!(ext("/nope."), ".");
        assert_eq!(random_boundary().len(), 60);
    }
}
