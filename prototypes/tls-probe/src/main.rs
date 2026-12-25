//! Прототип: может ли wreq повторить TLS/HTTP2-отпечаток и заголовки Go-клиента jacred-go.
//!
//! Эталон — jacred-go `core/tlsclient.go`: tls-client с профилем `Chrome_144`,
//! чей ClientHello совпадает с CloakBrowser 146 (тот, что получает `cf_clearance`),
//! User-Agent Chrome 146 под Linux и набор заголовков навигации в порядке Chrome.
//!
//! Запуск:
//! - `cargo run --release` — сверка отпечатка с Go-клиентом через tls.peet.ws;
//! - `cargo run --release -- fetch <url> [solution.json] [повторы]` — запрос к URL
//!   с заголовками jacred-go; `solution.json` — ответ flaresolverr-go `/v1`,
//!   из него берутся куки и User-Agent браузера.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use wreq::Client;
use wreq::header::{HeaderMap, HeaderName, HeaderValue, OrigHeaderMap};
use wreq_util::{Emulation, Platform, Profile};

const PROBE_URL: &str = "https://tls.peet.ws/api/all";

/// Отпечаток CloakBrowser 146, измеренный в jacred-go и совпадающий с Go-профилем `Chrome_144`.
const TARGET_JA4: &str = "t13d1516h2_8daaf6152771_d8a2da3f94cd";
const TARGET_H2: &str = "1:65536;2:0;4:6291456;6:262144|15663105|0|m,a,s,p";

/// jacred-go `defaultUserAgent`.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

/// jacred-go `chromeNavigationHeaders` плюс user-agent, sec-fetch-site и accept-encoding,
/// которые Go-клиент добавляет сам. Порядок — как в `chromeHeaderOrder`.
const JACRED_HEADERS: &[(&str, &str)] = &[
    (
        "sec-ch-ua",
        r#""Chromium";v="146", "Not-A.Brand";v="24", "Google Chrome";v="146""#,
    ),
    ("sec-ch-ua-mobile", "?0"),
    ("sec-ch-ua-platform", r#""Linux""#),
    ("upgrade-insecure-requests", "1"),
    ("user-agent", USER_AGENT),
    (
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
    ),
    ("sec-fetch-site", "none"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-user", "?1"),
    ("sec-fetch-dest", "document"),
    ("accept-encoding", "gzip, deflate, br"),
    ("accept-language", "en-US,en;q=0.9"),
    ("priority", "u=0, i"),
];

/// jacred-go `chromeHeaderOrder`: порядок, в котором Chrome отправляет заголовки.
/// Шире, чем `JACRED_HEADERS`: здесь есть cookie, referer и прочие, что ставит вызывающий.
const CHROME_HEADER_ORDER: &[&str] = &[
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

/// Заголовки, которые tls.peet.ws увидел от Go-клиента jacred-go (замер того же дня).
fn go_baseline_headers() -> Vec<String> {
    let mut v = vec![
        ":method: GET".to_string(),
        ":authority: tls.peet.ws".to_string(),
        ":scheme: https".to_string(),
        ":path: /api/all".to_string(),
    ];
    v.extend(JACRED_HEADERS.iter().map(|(k, val)| format!("{k}: {val}")));
    v
}

struct Variant {
    name: &'static str,
    profile: Profile,
    jacred_headers: bool,
}

fn build_client(v: &Variant) -> Result<Client> {
    let emulation = Emulation::builder()
        .profile(v.profile)
        .platform(Platform::Linux)
        .headers(!v.jacred_headers)
        .build();
    let mut builder = Client::builder().emulation(emulation);
    if v.jacred_headers {
        let mut headers = HeaderMap::new();
        let mut order = OrigHeaderMap::new();
        for (k, val) in JACRED_HEADERS {
            headers.insert(HeaderName::from_static(k), HeaderValue::from_static(val));
        }
        for k in CHROME_HEADER_ORDER {
            order.insert(*k);
        }
        builder = builder.default_headers(headers).orig_headers(order);
    }
    builder.build().context("сборка клиента")
}

struct Seen {
    http: String,
    ja4: String,
    h2: String,
    peet: String,
    headers: Vec<String>,
}

async fn probe(v: &Variant) -> Result<Seen> {
    let client = build_client(v)?;
    let resp = client.get(PROBE_URL).send().await.context("запрос")?;
    let status = resp.status();
    let body = resp.text().await.context("тело ответа")?;
    if !status.is_success() {
        bail!("HTTP {status}: {}", &body[..body.len().min(200)]);
    }
    let d: Value = serde_json::from_str(&body).context("разбор JSON")?;
    let s = |p: &str| {
        d.pointer(p)
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string()
    };
    let headers = d
        .pointer("/http2/sent_frames")
        .and_then(Value::as_array)
        .and_then(|frames| frames.iter().find(|f| f["frame_type"] == "HEADERS"))
        .and_then(|f| f["headers"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|h| h.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Ok(Seen {
        http: s("/http_version"),
        ja4: s("/tls/ja4"),
        h2: s("/http2/akamai_fingerprint"),
        peet: s("/tls/peetprint_hash"),
        headers,
    })
}

fn mark(ok: bool) -> &'static str {
    if ok { "✅" } else { "❌" }
}

/// jacred-go обжёгся на распаковке: fhttp по HTTP/2 распаковывал тело, но оставлял
/// `Content-Encoding`, и код распаковывал второй раз. Здесь проверяем, что wreq при
/// явно заданном `accept-encoding` распаковывает ответ ровно один раз.
async fn check_decompression() -> Result<()> {
    let client = build_client(&Variant {
        name: "",
        profile: Profile::Chrome146,
        jacred_headers: true,
    })?;
    for (path, flag) in [
        ("gzip", "gzipped"),
        ("brotli", "brotli"),
        ("deflate", "deflated"),
    ] {
        let url = format!("https://httpbin.org/{path}");
        let res: Result<()> = async {
            let resp = client.get(&url).send().await.context("запрос")?;
            let status = resp.status();
            let enc = resp
                .headers()
                .get("content-encoding")
                .map(|v| v.to_str().unwrap_or("?").to_string());
            let body = resp.text().await.context("тело ответа")?;
            let decoded = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|d| d[flag].as_bool())
                .unwrap_or(false);
            println!(
                "  {path:<8} HTTP {status}  тело распаковано {}  content-encoding после распаковки: {}",
                mark(decoded),
                enc.as_deref().unwrap_or("нет (снят)")
            );
            Ok(())
        }
        .await;
        if let Err(e) = res {
            println!("  {path:<8} ошибка: {e:#}");
        }
    }
    Ok(())
}

/// Куки и User-Agent из ответа flaresolverr-go `/v1` (`solution.cookies`, `solution.userAgent`).
struct Solution {
    cookie: String,
    names: Vec<String>,
    user_agent: Option<String>,
}

fn read_solution(path: &str) -> Result<Solution> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("чтение {path}"))?;
    let d: Value = serde_json::from_str(&raw).context("разбор ответа flaresolverr")?;
    let sol = &d["solution"];
    let cookies = sol["cookies"].as_array().context("нет solution.cookies")?;
    let pairs: Vec<(String, String)> = cookies
        .iter()
        .filter_map(|c| {
            Some((
                c["name"].as_str()?.to_string(),
                c["value"].as_str()?.to_string(),
            ))
        })
        .collect();
    Ok(Solution {
        cookie: pairs
            .iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
        names: pairs.into_iter().map(|(n, _)| n).collect(),
        user_agent: sol["userAgent"].as_str().map(String::from),
    })
}

/// Тело как текст: rutracker и многие другие трекеры отдают windows-1251.
fn decode_body(bytes: &[u8]) -> String {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
    if head.contains("windows-1251") {
        encoding_rs::WINDOWS_1251.decode(bytes).0.into_owned()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn title_of(body: &str) -> &str {
    let lower = body.to_ascii_lowercase();
    match (lower.find("<title>"), lower.find("</title>")) {
        (Some(a), Some(b)) if b > a + 7 => body[a + 7..b].trim(),
        _ => "—",
    }
}

/// Запрос к URL с заголовками jacred-go, по желанию с куками и UA из ответа flaresolverr-go.
/// Значения кук не печатаются никогда — только имена (правило из jacred-go).
async fn fetch_mode(url: &str, solution_path: Option<&str>, repeats: u32) -> Result<()> {
    let client = build_client(&Variant {
        name: "",
        profile: Profile::Chrome146,
        jacred_headers: true,
    })?;
    let solution = solution_path.map(read_solution).transpose()?;
    if let Some(s) = &solution {
        println!("куки из flaresolverr: {}", s.names.join(", "));
        match &s.user_agent {
            Some(ua) if ua == USER_AGENT => println!("UA браузера совпадает с нашим ✅"),
            Some(ua) => println!("UA браузера отличается, подставляю его: {ua}"),
            None => println!("UA браузера в ответе нет"),
        }
    }
    for i in 1..=repeats {
        if i > 1 {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        let mut req = client.get(url);
        if let Some(s) = &solution {
            req = req.header("cookie", &s.cookie);
            if let Some(ua) = s.user_agent.as_deref().filter(|ua| *ua != USER_AGENT) {
                req = req.header("user-agent", ua);
            }
        }
        let resp = req.send().await.context("запрос")?;
        let status = resp.status();
        let mitigated = resp
            .headers()
            .get("cf-mitigated")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("—")
            .to_string();
        let bytes = resp.bytes().await.context("тело ответа")?;
        let body = decode_body(&bytes);
        let challenge = ["Just a moment", "cf_chl_opt", "challenge-platform"]
            .iter()
            .any(|m| body.contains(m));
        let topics = body.matches("viewtopic.php?t=").count();
        println!(
            "#{i}: HTTP {status}  cf-mitigated: {mitigated}  {} байт  челлендж: {}  ссылок на темы: {topics}  title: {}",
            bytes.len(),
            if challenge { "да" } else { "нет" },
            title_of(&body)
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => fingerprint_mode().await,
        Some("fetch") => {
            let url = args
                .get(1)
                .context("использование: tls-probe fetch <url> [solution.json] [повторы]")?;
            let repeats = args.get(3).map(|s| s.parse()).transpose()?.unwrap_or(1);
            fetch_mode(url, args.get(2).map(String::as_str), repeats).await
        }
        Some(other) => bail!(
            "неизвестный режим {other}; без аргументов — сверка отпечатка, `fetch <url> [solution.json] [повторы]` — запрос"
        ),
    }
}

async fn fingerprint_mode() -> Result<()> {
    let variants = [
        Variant {
            name: "Chrome144, заголовки wreq-util",
            profile: Profile::Chrome144,
            jacred_headers: false,
        },
        Variant {
            name: "Chrome146, заголовки wreq-util",
            profile: Profile::Chrome146,
            jacred_headers: false,
        },
        Variant {
            name: "Chrome144, заголовки jacred-go",
            profile: Profile::Chrome144,
            jacred_headers: true,
        },
        Variant {
            name: "Chrome146, заголовки jacred-go",
            profile: Profile::Chrome146,
            jacred_headers: true,
        },
    ];
    let baseline = go_baseline_headers();

    for v in &variants {
        println!("=== {} ===", v.name);
        match probe(v).await {
            Err(e) => println!("  ошибка: {e:#}"),
            Ok(seen) => {
                println!("  http  {} {}", mark(seen.http == "h2"), seen.http);
                println!("  ja4   {} {}", mark(seen.ja4 == TARGET_JA4), seen.ja4);
                println!("  h2    {} {}", mark(seen.h2 == TARGET_H2), seen.h2);
                println!("  peet     {}", seen.peet);
                if seen.headers == baseline {
                    println!("  заголовки ✅ совпадают с Go побайтово, в том же порядке");
                } else {
                    println!("  заголовки ❌ отличаются от Go:");
                    let width = seen.headers.len().max(baseline.len());
                    for i in 0..width {
                        let got = seen.headers.get(i).map(String::as_str).unwrap_or("—");
                        let want = baseline.get(i).map(String::as_str).unwrap_or("—");
                        let m = if got == want { "  " } else { "≠ " };
                        println!("    {m}{got}");
                        if got != want {
                            println!("      Go: {want}");
                        }
                    }
                }
            }
        }
        println!();
    }

    println!("=== Распаковка ответа (Chrome146, заголовки jacred-go) ===");
    check_decompression().await
}
