//! Сверка ответов Rust-сервера с ответами jacred-go, записанными
//! `tools/server-golden` (`responses.json` или вывод `run`).
//!
//! Тело сравнивается побайтово. Исключения:
//! - даты «сейчас» (pubDate/publishDate раздачи без даты) и возраст раздачи в
//!   Prowlarr маскируются — они зависят от часов;
//! - `Category` сортируется: Go собирает категории из карты, и при двух и больше
//!   их порядок случаен;
//! - ответ, порядок которого в Go случаен (`unordered`: генератор получил разные
//!   ответы на один запрос), сравнивается без учёта порядка строк;
//! - ответ, у которого в Go случаен состав (`unstable`: частичный поиск с лимитом
//!   чтения выбирает ключи в порядке обхода карты), по телу не сравнивается;
//! - тело статики (`hashBody`) сравнивается по SHA-256 и длине;
//! - `Last-Modified` сравнивается только по наличию (время запуска или файла),
//!   `now`, `modifiedAt` и `ageSeconds` в `/stats/meta` маскируются, граница
//!   `multipart/byteranges` — тоже (она случайна);
//! - `/admin/*`: время следующего запуска (`nextRun`), дата в имени архива и
//!   тексты ошибок разбора JSON и tar (у serde и крейта tar свои) маскируются;
//!   `null` вместо пустых `globalproxy` и `list` у Go — то же, что `[]`;
//!   архив (`archive`) сравнивается распакованным: заголовки tar без цифр
//!   размера, времени и контрольной суммы (сумма у Rust проверяется), `created` в
//!   `MANIFEST.json` замаскирован; файлы после запроса (`files`) — побайтово;
//! - атрибуты Torznab `language` в ответе Go переводятся из кодов в английские
//!   названия языков (`go_language_names`): это осознанное отличие от Go;
//! - в caps Go к параметрам поиска дописывается `imdbid` (`go_caps`) — тоже
//!   осознанное отличие;
//! - настройки, которых здесь нет, убираются из JSON и `init.yaml` Go
//!   (`removed.rs`), а страницы, которые здесь другие, сверяются с файлами
//!   `wwwroot` (`OWN_PAGES`);
//! - прочие осознанные отличия от Go — в `DEVIATIONS`.

#[path = "../../../config/tests/support/removed.rs"]
mod removed;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use ulov_server::{Request, Server};

const COMPARED_HEADERS: [&str; 18] = [
    "Content-Type",
    "X-Cache",
    "Allow",
    "X-Content-Type-Options",
    "Access-Control-Allow-Origin",
    "Access-Control-Allow-Headers",
    "Access-Control-Allow-Methods",
    "Access-Control-Allow-Private-Network",
    "Cache-Control",
    "Pragma",
    "Expires",
    "Vary",
    "Last-Modified",
    "Content-Length",
    "Accept-Ranges",
    "Content-Range",
    "Location",
    "Content-Disposition",
];

/// Осознанные отличия: часть адреса (с `$` — его конец) → что есть в ответе Go
/// и чего не должно быть в ответе Rust.
const DEVIATIONS: &[(&str, &str)] = &[
    // Сводный индексатор Prowlarr — id 1; Go считает `1` именем трекера, и выдача пуста.
    ("/api/v1/indexer/1/newznab?", r#"total="0""#),
    // Лента новых раздач (`tests/feed.rs`): у Go она пуста.
    ("/torznab/api?t=search$", r#"total="0""#),
];

/// Страницы, которые отличаются от Go-шных, и размер файла у Go: по нему ответ Go
/// узнаётся в эталоне.
const OWN_PAGES: [(&str, usize); 7] = [
    ("index.html", 86566),
    ("settings.html", 49136),
    ("stats.html", 57659),
    ("trackers.html", 19941),
    ("schedule.html", 20183),
    ("manifest.json", 713),
    ("assets/app.js", 9653),
];

/// Название и адрес программы в ответах Go — на наши.
fn our_name(body: &str) -> String {
    [
        ("<ShortName>jacred-go<", "<ShortName>Ulov<"),
        ("<title>jacred<", "<title>Ulov<"),
        ("title=\"jacred\"", "title=\"Ulov\""),
        ("jacred (all trackers)", "Ulov (all trackers)"),
        ("Aggregated jacred search", "Aggregated Ulov search"),
        ("jacred tracker: ", "Ulov tracker: "),
        (
            "github.com/jacred-fdb/jacred<",
            "github.com/trinity-aml/ulov<",
        ),
    ]
    .iter()
    .fold(body.to_string(), |s, (go, ours)| s.replace(go, ours))
}

/// Браузер по умолчанию в перечитанном `init.yaml`: у Go — `auto` без окна, здесь —
/// CloakBrowser с окном. Ответ Go меняется, только если у нас стоит наше умолчание.
fn our_browser(ours: &str, go: &str) -> String {
    let pairs = [
        (
            "  headless: true\n  browser_backend: \"\"\n",
            "  headless: false\n  browser_backend: cloakbrowser\n",
        ),
        (
            "\"flaresolverr_go\": {\n    \"headless\": true\n",
            "\"flaresolverr_go\": {\n    \"browser_backend\": \"cloakbrowser\",\n    \"headless\": false\n",
        ),
    ];
    pairs
        .iter()
        .filter(|(_, mine)| ours.contains(mine))
        .fold(go.to_string(), |s, (theirs, mine)| s.replace(theirs, mine))
}

/// Наш файл вместо Go-шного, если ответ Go — один из [`OWN_PAGES`] целиком.
fn own_page(c: &Case) -> Option<Vec<u8>> {
    if !c.hash_body || c.status != 200 {
        return None;
    }
    let len: usize = c.body.rsplit_once(" len=")?.1.parse().ok()?;
    let (file, _) = OWN_PAGES.iter().find(|p| p.1 == len)?;
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/wwwroot/");
    Some(std::fs::read(format!("{root}{file}")).unwrap())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Case {
    pub variant: String,
    method: String,
    pub url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    remote: String,
    #[serde(default)]
    skip_body: bool,
    #[serde(default)]
    hash_body: bool,
    /// После запроса фоновая задача пишет этот файл (`/stats/refresh`).
    #[serde(default)]
    wait_file: String,
    /// Тело запроса: текст или байты в hex.
    #[serde(default)]
    req_body: String,
    #[serde(default)]
    req_body_hex: String,
    /// Тело ответа — tar.gz (в эталоне — hex).
    #[serde(default)]
    archive: bool,
    status: u16,
    out_headers: BTreeMap<String, String>,
    body: String,
    #[serde(default)]
    unordered: bool,
    #[serde(default)]
    unstable: bool,
    /// Файлы рабочего каталога после запроса (`None` — файла нет).
    #[serde(default)]
    files_out: BTreeMap<String, Option<String>>,
}

/// Итог сверки.
#[derive(Default)]
pub struct Outcome {
    pub failures: Vec<String>,
    /// Сравнено без учёта порядка.
    pub unordered: usize,
    /// Тело не сравнивалось: у Go случаен состав ответа.
    pub unstable: usize,
}

static PUB_DATE_NOW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<pubDate>[^<]* 20(2[6-9]|[3-9][0-9]) [^<]*</pubDate>").unwrap());
static PUBLISH_DATE_NOW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""publishDate":"20(2[6-9]|[3-9][0-9])-[^"]*""#).unwrap());
static CATEGORY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""Category":\[([0-9,]*)\]"#).unwrap());
static AGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(age|ageHours|ageMinutes)":[-0-9.e+]+"#).unwrap());
static META_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(now|modifiedAt)":"[^"]*""#).unwrap());
static META_AGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#","ageSeconds":[0-9-]+"#).unwrap());
static BOUNDARY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"boundary=[0-9a-f]{60}").unwrap());
static NEXT_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""nextRun":"[^"]*""#).unwrap());
static PARSE_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#""(invalid JSON|not a readable tar archive|unreadable MANIFEST\.json): (?:[^"\\]|\\.)*""#,
    )
    .unwrap()
});
static NULL_LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(globalproxy|list)": null"#).unwrap());
static DISPOSITION_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9]{2}-[0-9]{2}-[0-9]{4}\.tar\.gz").unwrap());
static CREATED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""created": "[^"]*""#).unwrap());
static ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)    <item>\n.*?    </item>\n").unwrap());
static SITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\n      <torznab:attr name="site" value="([^"]*)"/>\n"#).unwrap()
});
static LANGUAGES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:      <torznab:attr name="language" value="[^"]*"/>\n)+"#).unwrap()
});
static LANGUAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"name="language" value="([^"]*)""#).unwrap());

/// Осознанное отличие от Go: атрибуты Torznab `language` — английские названия
/// языков (`ulov_server::torznablang`), а не коды. Здесь ожидание Go
/// переводится теми же правилами, а остальное в `<item>` сравнивается побайтово.
///
/// У Go первым идёт основной язык (догадка по алфавиту названия, у toloka и
/// mazepa — `ukr`), за ним — коды записи без повторов и без основного. Коды
/// переводятся в названия, основной остаётся первым, прочие — по порядку.
/// Основной — украинский и у сводной раздачи, все трекеры которой украинские
/// (`site` «toloka, mazepa»): тогда догадка Go не говорит, был ли её язык и
/// среди языков записи, и считается, что не был. В эталоне таких раздач нет;
/// у `replay` на настоящем `Data` такая раздача может разойтись на этот язык.
fn go_language_names(body: &str) -> String {
    if !body.contains(r#"<torznab:attr name="language""#) {
        return body.to_string();
    }
    ITEM.replace_all(body, |item: &regex::Captures| {
        let item = &item[0];
        let site = SITE.captures(item).map(|c| xml_unescape(&c[1]));
        let ukrainian = site.is_some_and(|s| ulov_server::torznablang::is_ukrainian_tracker(&s));
        LANGUAGES
            .replace(item, |run: &regex::Captures| {
                let codes: Vec<String> = LANGUAGE
                    .captures_iter(&run[0])
                    .map(|c| xml_unescape(&c[1]))
                    .collect();
                let primary = if ukrainian { "ukr" } else { codes[0].as_str() };
                ulov_server::torznablang::resolve(primary, &codes[1..])
                    .iter()
                    .map(|n| format!("      <torznab:attr name=\"language\" value=\"{n}\"/>\n"))
                    .collect::<String>()
            })
            .into_owned()
    })
    .into_owned()
}

static SERIES_REQUEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?&](t=tv(search)?|cat=5[0-9]{3})(&|,|$)").unwrap());
static SONARR_MARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^(      <title>)(?:\[[^]\n]+\] [^\n]+? - \d+(?:-\d+)?|[^\n]+? S\d{2,}(?:E\d+(?:-E\d+)?|-S\d+)?) / ",
    )
    .unwrap()
});

/// Осознанное отличие от Go: у сериалов в начале названия — пометка для Sonarr
/// (`Scrubs S01 / …`). Здесь она убирается из ответа Rust, и остаток
/// сравнивается побайтово; какой она должна быть, проверяет `tests/season.rs`.
fn without_sonarr_marks(url: &str, ours: &str) -> String {
    if url.contains("/api") && SERIES_REQUEST.is_match(url) {
        SONARR_MARK.replace_all(ours, "$1").into_owned()
    } else {
        ours.to_string()
    }
}

/// Осознанное отличие от Go: поиск по `imdbid` (`idsearch.rs`), и caps его
/// объявляет. Строки режимов поиска из ответа Go и как они выглядят здесь; всё
/// остальное в caps сравнивается побайтово.
const CAPS_IMDBID: [(&str, &str); 3] = [
    (
        r#"<search available="yes" supportedParams="q"/>"#,
        r#"<search available="yes" supportedParams="q,imdbid"/>"#,
    ),
    (
        r#"<tv-search available="yes" supportedParams="q,season,ep"/>"#,
        r#"<tv-search available="yes" supportedParams="q,imdbid,season,ep"/>"#,
    ),
    (
        r#"<movie-search available="yes" supportedParams="q"/>"#,
        r#"<movie-search available="yes" supportedParams="q,imdbid"/>"#,
    ),
];

/// Caps Go с `imdbid`; прочие тела — как есть. Строки режимов нет или она не
/// одна — паника: правило устарело.
fn go_caps(body: &str) -> String {
    if !body.contains("<caps>") {
        return body.to_string();
    }
    CAPS_IMDBID
        .iter()
        .fold(body.to_string(), |body, (go, ours)| {
            assert_eq!(
                body.matches(go).count(),
                1,
                "caps Go без строки {go}: {body}"
            );
            body.replace(go, ours)
        })
}

/// Обратное к `xml_escape` сервера.
fn xml_unescape(s: &str) -> String {
    [
        ("&#34;", "\""),
        ("&#39;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&#x9;", "\t"),
        ("&#xA;", "\n"),
        ("&#xD;", "\r"),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(s.to_string(), |s, (from, to)| s.replace(from, to))
}

fn mask(body: &str) -> String {
    let b = PUB_DATE_NOW.replace_all(body, "<pubDate>NOW</pubDate>");
    let b = PUBLISH_DATE_NOW.replace_all(&b, r#""publishDate":"NOW""#);
    let b = CATEGORY.replace_all(&b, |m: &regex::Captures| {
        let mut ids: Vec<i64> = m[1].split(',').filter_map(|x| x.parse().ok()).collect();
        ids.sort_unstable();
        let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
        format!(r#""Category":[{}]"#, ids.join(","))
    });
    let b = AGE.replace_all(&b, r#""$1":0"#);
    let b = META_TIME.replace_all(&b, r#""$1":"NOW""#);
    let b = NEXT_RUN.replace_all(&b, r#""nextRun":"NEXT""#);
    let b = PARSE_ERROR.replace_all(&b, r#""$1: ERR""#);
    let b = NULL_LIST.replace_all(&b, r#""$1": []"#);
    META_AGE.replace_all(&b, "").into_owned()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn octal(field: &[u8]) -> u64 {
    let s: String = field
        .iter()
        .map(|&b| b as char)
        .filter(|c| c.is_digit(8))
        .collect();
    u64::from_str_radix(&s, 8).unwrap_or(0)
}

/// tar.gz описанием для сравнения: заголовок gzip, затем блоки tar с
/// замаскированными размером, временем и контрольной суммой и данные. У
/// своего архива (`ours`) проверяются сумма и время (сейчас).
fn describe_archive(gz: &[u8], ours: bool) -> Result<String, String> {
    use std::io::Read;
    if gz.len() < 10 {
        return Err(format!("короткий gzip: {}", gz.len()));
    }
    let mut out = format!("gzip {:02x?}\n", &gz[..10]);
    let mut tar = Vec::new();
    flate2::read::MultiGzDecoder::new(gz)
        .read_to_end(&mut tar)
        .map_err(|e| format!("gzip: {e}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut pos = 0;
    while pos + 512 <= tar.len() {
        let h = &tar[pos..pos + 512];
        pos += 512;
        if h.iter().all(|&b| b == 0) {
            out.push_str("ZERO\n");
            continue;
        }
        let size = octal(&h[124..136]) as usize;
        // Цифры размера, времени и суммы — маска; NUL и пробелы между ними
        // должны совпасть с Go.
        let mut masked = h.to_vec();
        for b in &mut masked[124..156] {
            if b.is_ascii_digit() {
                *b = b'*';
            }
        }
        if ours {
            let sum: u64 = h
                .iter()
                .enumerate()
                .map(|(i, &b)| {
                    if (148..156).contains(&i) {
                        32
                    } else {
                        u64::from(b)
                    }
                })
                .sum();
            if sum != octal(&h[148..156]) {
                return Err(format!(
                    "неверная сумма заголовка: {}",
                    masked.escape_ascii()
                ));
            }
            let mtime = octal(&h[136..148]);
            if h[156] == b'0' && mtime.abs_diff(now) > 600 {
                return Err(format!("время в заголовке не «сейчас»: {mtime}"));
            }
        }
        let name =
            String::from_utf8_lossy(h[..100].split(|&b| b == 0).next().unwrap()).into_owned();
        let data = tar.get(pos..pos + size).ok_or("архив оборван")?;
        let mut text = String::from_utf8_lossy(data).into_owned();
        if name == "MANIFEST.json" {
            text = CREATED
                .replace_all(&text, r#""created": "NOW""#)
                .into_owned();
        }
        if !ours && name == "init.yaml" {
            text = removed::yaml(&text);
        }
        let padded = size.div_ceil(512) * 512;
        let pad = tar.get(pos + size..pos + padded).ok_or("архив оборван")?;
        if pad.iter().any(|&b| b != 0) {
            return Err(format!("{name}: не нули после данных"));
        }
        pos += padded;
        out.push_str(&format!("{}\n{text}\n", masked.escape_ascii()));
    }
    if pos != tar.len() {
        out.push_str(&format!("хвост {} байт\n", tar.len() - pos));
    }
    Ok(out)
}

/// Тело с границей `multipart/byteranges`, заменённой на `BOUNDARY`, как в эталоне.
fn unbound(resp: &ulov_server::Response) -> Vec<u8> {
    const MULTIPART: &str = "multipart/byteranges; boundary=";
    let Some(b) = resp
        .header_value("Content-Type")
        .and_then(|ct| ct.strip_prefix(MULTIPART))
    else {
        return resp.body.clone();
    };
    let (b, mut out, mut rest) = (b.as_bytes(), Vec::new(), resp.body.as_slice());
    while let Some(i) = rest.windows(b.len()).position(|w| w == b) {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(b"BOUNDARY");
        rest = &rest[i + b.len()..];
    }
    out.extend_from_slice(rest);
    out
}

fn sha256_label(body: &[u8]) -> String {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(body);
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex} len={}", body.len())
}

fn mask_header(name: &str, v: Option<&str>) -> Option<String> {
    let v = v?;
    Some(match name {
        "Last-Modified" => "SET".into(),
        "Content-Type" => BOUNDARY.replace_all(v, "boundary=BOUNDARY").into_owned(),
        "Content-Disposition" => DISPOSITION_DATE
            .replace_all(v, "DATE.tar.gz")
            .replace("jacred-settings", "ulov-settings"),
        _ => v.to_string(),
    })
}

/// Ответ без порядка: в JSON массивы отсортированы, в XML — `<item>`.
fn unordered(body: &str) -> String {
    match serde_json::from_str::<Value>(body) {
        Ok(mut v) => {
            sort_arrays(&mut v);
            v.to_string()
        }
        Err(_) => {
            let Some(start) = body.find("    <item>") else {
                return body.to_string();
            };
            let end = body
                .rfind("    </item>\n")
                .map_or(body.len(), |i| i + "    </item>\n".len());
            let mut items: Vec<&str> = body[start..end].split_inclusive("    </item>\n").collect();
            items.sort_unstable();
            format!("{}{}{}", &body[..start], items.concat(), &body[end..])
        }
    }
}

fn sort_arrays(v: &mut Value) {
    match v {
        Value::Array(a) => {
            a.iter_mut().for_each(sort_arrays);
            a.sort_by_key(|x| x.to_string());
        }
        Value::Object(m) => m.values_mut().for_each(sort_arrays),
        _ => {}
    }
}

/// Прогоняет запросы по порядку на сервере своего варианта.
pub async fn compare(cases: &[Case], mut server_for: impl FnMut(&str) -> Arc<Server>) -> Outcome {
    let mut out = Outcome::default();
    let failures = &mut out.failures;
    for (i, c) in cases.iter().enumerate() {
        let s = server_for(&c.variant);
        let mut headers = HeaderMap::new();
        for (k, v) in &c.headers {
            headers.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        let remote: SocketAddr = c.remote.parse().unwrap();
        let body = if c.req_body_hex.is_empty() {
            c.req_body.as_bytes().to_vec()
        } else {
            unhex(&c.req_body_hex)
        };
        let req = Request::from_target(
            Method::from_bytes(c.method.as_bytes()).unwrap(),
            &c.url,
            headers,
            Some(remote.ip().to_canonical()),
        )
        .unwrap()
        .with_body(body);
        let resp = s.handle(req).await;
        if !c.wait_file.is_empty() {
            s.wait_background().await;
        }
        let label = format!("#{i} [{}] {} {}", c.variant, c.method, c.url);
        if resp.status != c.status {
            failures.push(format!(
                "{label}: код {} вместо {}: {}",
                resp.status,
                c.status,
                String::from_utf8_lossy(&resp.body)
            ));
            continue;
        }
        let page = own_page(c);
        for h in COMPARED_HEADERS {
            let ours = mask_header(h, resp.header_value(h));
            let mut theirs = mask_header(h, c.out_headers.get(h).map(String::as_str));
            if let (Some(p), "Content-Length", Some(len)) = (&page, h, &mut theirs) {
                *len = p.len().to_string();
            }
            if ours != theirs {
                failures.push(format!(
                    "{label}: заголовок {h}: {ours:?} вместо {:?}",
                    c.out_headers.get(h)
                ));
            }
        }
        for (path, want) in &c.files_out {
            let got = std::fs::read(s.work_dir().join(path))
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            let want = &want
                .as_deref()
                .map(|w| our_browser(got.as_deref().unwrap_or(""), &removed::yaml(w)));
            if &got != want {
                failures.push(format!(
                    "{label}: файл {path}:\n  Rust: {got:?}\n  Go:   {want:?}"
                ));
            }
        }
        if c.skip_body {
            continue;
        }
        if c.archive {
            let ours = describe_archive(&resp.body, true);
            let theirs = describe_archive(&unhex(&c.body), false)
                .map(|t| our_browser(ours.as_deref().unwrap_or(""), &t));
            match (ours, theirs) {
                (Ok(ours), Ok(theirs)) if ours == theirs => {}
                (ours, theirs) => {
                    let (ours, theirs) = (ours.unwrap_or_else(|e| e), theirs.unwrap_or_else(|e| e));
                    let (o, t): (Vec<&str>, Vec<&str>) =
                        (ours.lines().collect(), theirs.lines().collect());
                    let i = (0..o.len().max(t.len()))
                        .find(|&i| o.get(i) != t.get(i))
                        .unwrap_or(0);
                    failures.push(format!(
                        "{label}: архив, строка {i}:\n  Rust: {:?}\n  Go:   {:?}",
                        o.get(i),
                        t.get(i)
                    ));
                }
            }
            continue;
        }
        if c.unstable {
            out.unstable += 1;
            continue;
        }
        let body = unbound(&resp);
        let ours = if c.hash_body {
            sha256_label(&body)
        } else {
            without_sonarr_marks(&c.url, &mask(&String::from_utf8_lossy(&body)))
        };
        let theirs = match &page {
            Some(p) => sha256_label(p),
            None => {
                let go = our_name(&go_language_names(&go_caps(&removed::json(&mask(&c.body)))));
                our_browser(&ours, &go)
            }
        };
        if let Some((_, go)) = DEVIATIONS.iter().find(|d| {
            let url =
                d.0.strip_suffix('$')
                    .map_or(c.url.contains(d.0), |end| c.url.ends_with(end));
            url && theirs.contains(d.1)
        }) {
            if ours.contains(go) {
                failures.push(format!(
                    "{label}: ожидалось отличие от Go, а ответ тот же: {ours}"
                ));
            }
            continue;
        }
        let (ours, theirs) = if c.unordered {
            out.unordered += 1;
            (unordered(&ours), unordered(&theirs))
        } else {
            (ours, theirs)
        };
        if ours != theirs {
            failures.push(format!("{label}:\n  Rust: {ours}\n  Go:   {theirs}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{go_caps, go_language_names};

    fn item(site: &str, langs: &[&str]) -> String {
        let mut s = format!(
            "    <item>\n      <title>x</title>\n      <torznab:attr name=\"site\" value=\"{site}\"/>\n"
        );
        for l in langs {
            s.push_str(&format!(
                "      <torznab:attr name=\"language\" value=\"{l}\"/>\n"
            ));
        }
        s + "      <torznab:attr name=\"year\" value=\"1999\"/>\n    </item>\n"
    }

    #[test]
    fn go_caps_get_imdbid() {
        let line = |mode: &str, params: &str| {
            format!("    <{mode} available=\"yes\" supportedParams=\"{params}\"/>\n")
        };
        let caps = |params: [&str; 3]| {
            format!(
                "<caps>\n{}{}{}</caps>",
                line("search", params[0]),
                line("tv-search", params[1]),
                line("movie-search", params[2])
            )
        };
        let go = caps(["q", "q,season,ep", "q"]);
        let want = caps(["q,imdbid", "q,imdbid,season,ep", "q,imdbid"]);
        assert_eq!(go_caps(&go), want);
        assert_eq!(go_caps("<rss></rss>"), "<rss></rss>");
        // Переводить уже нечего: правило обязано упасть.
        assert!(std::panic::catch_unwind(|| go_caps(&want)).is_err());
    }

    #[test]
    fn go_language_codes_become_names() {
        let go = format!(
            "<rss>\n{}{}{}{}  </channel>",
            item("rutor", &["eng", "rus"]),
            item("toloka", &["ukr", "rus"]),
            item("kinozal, rutor, selezen", &["rus", "und", "fre", "eng"]),
            // Все трекеры украинские: основной — украинский, догадки Go нет.
            item("toloka,&#x9;mazepa", &["rus", "ukr"]),
        );
        let want = format!(
            "<rss>\n{}{}{}{}  </channel>",
            item("rutor", &["English", "Russian"]),
            item("toloka", &["Ukrainian", "Russian"]),
            item("kinozal, rutor, selezen", &["Russian", "English", "French"]),
            item("toloka,&#x9;mazepa", &["Ukrainian"]),
        );
        assert_eq!(go_language_names(&go), want);
        assert_eq!(go_language_names("{\"Results\":[]}"), "{\"Results\":[]}");
    }
}
