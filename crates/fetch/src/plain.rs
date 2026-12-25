//! Обычный GET без отпечатка Chrome и без `Fetcher` — для `/dev/testfetch`,
//! который в Go проверяет сайт стандартным `http.Client` (до 10 редиректов).

use std::time::Duration;

use futures_util::StreamExt;
use wreq::redirect;

/// Ответ: код и не больше `limit` байт тела.
pub struct PlainResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// GET с `User-Agent` и, если она не пуста, кукой. Ошибка — текст клиента.
pub async fn plain_get(
    url: &str,
    user_agent: &str,
    cookie: &str,
    timeout: Duration,
    limit: usize,
) -> Result<PlainResponse, String> {
    let client = wreq::Client::builder()
        .redirect(redirect::Policy::limited(10))
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.get(url).header("User-Agent", user_agent);
    if !cookie.is_empty() {
        req = req.header("Cookie", cookie);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    // Как `io.ReadAll` с отброшенной ошибкой: остаётся прочитанное.
    while let Some(Ok(chunk)) = stream.next().await {
        body.extend_from_slice(&chunk);
        if body.len() >= limit {
            break;
        }
    }
    body.truncate(limit);
    Ok(PlainResponse { status, body })
}
