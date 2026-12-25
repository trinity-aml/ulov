//! Браузер для обхода Cloudflare: flaresolverr-go за HTTP API `/v1`.
//!
//! jacred-go держит flaresolverr-go библиотекой внутри процесса; здесь он
//! отдельный процесс, а [`FlareBackend`] — то, что от него нужно сборщику:
//! запрос `/v1` и пересоздание службы (одна служба проходит только один
//! холодный челлендж — раздел «Один процесс — один солв» в Go-шном CLAUDE.md).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Кука в запросе и ответе `/v1`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub domain: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
}

/// Значение куки в отладочный вывод не попадает.
impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cookie")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Запрос `/v1` — только поля, которые использует jacred-go.
#[derive(Clone, Debug, Default, Serialize)]
pub struct V1Request {
    pub cmd: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<Cookie>,
    #[serde(rename = "maxTimeout", skip_serializing_if = "is_zero")]
    pub max_timeout: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub session_ttl_minutes: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(rename = "postData", skip_serializing_if = "String::is_empty")]
    pub post_data: String,
    #[serde(rename = "waitInSeconds", skip_serializing_if = "is_zero")]
    pub wait_in_seconds: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tabs_till_verify: Option<i64>,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct V1Response {
    pub status: String,
    pub message: String,
    pub solution: Option<Solution>,
}

impl V1Response {
    /// Ответ, которого служба не дала: сбой соединения, не тот формат.
    pub fn error(message: impl Into<String>) -> V1Response {
        V1Response {
            status: "error".into(),
            message: message.into(),
            solution: None,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Solution {
    pub url: String,
    pub status: i64,
    pub response: String,
    pub cookies: Vec<Cookie>,
    #[serde(rename = "userAgent")]
    pub user_agent: String,
    pub turnstile_token: String,
}

/// Браузерная служба.
pub trait FlareBackend: Send + Sync {
    /// Запрос `/v1`. Сбой самой службы — ответ со статусом `error`.
    fn request(&self, req: V1Request, timeout: Duration) -> BoxFuture<'_, V1Response>;
    /// Пересоздать службу; `false` — не вышло или нечего пересоздавать.
    fn recycle<'a>(&'a self, reason: &'a str) -> BoxFuture<'a, bool>;
    /// Остановить службу при выходе.
    fn close(&self) -> BoxFuture<'_, ()>;
}

/// flaresolverr-go, запущенный кем-то другим: запросы идут на его адрес,
/// пересоздать его нельзя. Через него же `FlareProcess` говорит со своей службой.
#[derive(Clone)]
pub struct HttpFlare {
    endpoint: String,
    client: wreq::Client,
}

impl HttpFlare {
    /// `base` — адрес службы, например `http://127.0.0.1:8191`.
    pub fn new(base: &str) -> HttpFlare {
        HttpFlare {
            endpoint: format!("{}/v1", base.trim_end_matches('/')),
            client: wreq::Client::builder()
                .no_proxy()
                .build()
                .expect("клиент для flaresolverr"),
        }
    }

    pub async fn call(&self, req: &V1Request, timeout: Duration) -> V1Response {
        let sent = self
            .client
            .post(&self.endpoint)
            .json(req)
            .timeout(timeout)
            .send()
            .await;
        let resp = match sent {
            Ok(r) => r,
            Err(e) => return V1Response::error(format!("flaresolverr unreachable: {e}")),
        };
        let status = resp.status();
        match resp.bytes().await {
            Ok(body) => match serde_json::from_slice::<V1Response>(&body) {
                Ok(v) => v,
                Err(_) => V1Response::error(format!(
                    "flaresolverr answered HTTP {status} with no V1 response"
                )),
            },
            Err(e) => V1Response::error(format!("flaresolverr response: {e}")),
        }
    }
}

impl FlareBackend for HttpFlare {
    fn request(&self, req: V1Request, timeout: Duration) -> BoxFuture<'_, V1Response> {
        Box::pin(async move { self.call(&req, timeout).await })
    }

    /// Пересоздать по HTTP нельзя: такого эндпоинта у flaresolverr-go нет.
    /// Остаётся сказать в лог (не чаще, чем `Fetcher` пытается пересоздавать,
    /// то есть раза в 5 минут), что службу пора перезапустить снаружи: одна
    /// служба проходит только один холодный челлендж.
    fn recycle<'a>(&'a self, reason: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            tracing::warn!(
                "flaresolverr: {reason}; the service at {} cannot be replaced over HTTP — restart it if challenges keep failing",
                self.endpoint
            );
            false
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_json_has_only_set_fields() {
        let req = V1Request {
            cmd: "request.get".into(),
            url: "https://a.org/".into(),
            max_timeout: 90000,
            wait_in_seconds: 8,
            session: "jacred-shared".into(),
            session_ttl_minutes: 60,
            tabs_till_verify: Some(1),
            cookies: vec![Cookie {
                name: "a".into(),
                value: "1".into(),
                path: "/".into(),
                ..Cookie::default()
            }],
            ..V1Request::default()
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"cmd":"request.get","cookies":[{"name":"a","value":"1","path":"/"}],"maxTimeout":90000,"session":"jacred-shared","session_ttl_minutes":60,"url":"https://a.org/","waitInSeconds":8,"tabs_till_verify":1}"#
        );
    }

    #[test]
    fn response_reads_flaresolverr_json() {
        let v: V1Response = serde_json::from_str(
            r#"{"status":"ok","message":"Challenge solved!","startTimestamp":1,"solution":{"url":"https://a.org/x","status":200,"headers":{},"response":"<html>","cookies":[{"name":"cf_clearance","value":"v","domain":".a.org","path":"/","expires":1.5,"httpOnly":true}],"userAgent":"UA","turnstile_token":"t"}}"#,
        )
        .unwrap();
        let s = v.solution.unwrap();
        assert_eq!(
            (v.status.as_str(), s.status, s.user_agent.as_str()),
            ("ok", 200, "UA")
        );
        assert_eq!(s.cookies[0].name, "cf_clearance");
        assert_eq!(s.turnstile_token, "t");
        assert!(!format!("{:?}", s.cookies).contains("value: \"v\""));
    }
}
