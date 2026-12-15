//! SSE 스트리밍 POST 공통 처리: 상태 코드 오류, 유휴 타임아웃, 취소.

use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::ProviderError;
use crate::sse::{SseEvent, SseParser};

#[derive(Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    idle_timeout: Duration,
}

/// 이벤트 처리기가 스트림을 끝내라고 알릴 때 쓴다.
pub enum Flow {
    Continue,
    Done,
}

impl HttpClient {
    pub fn new(idle_timeout: Duration) -> Result<Self, ProviderError> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .user_agent(concat!("kkotge-agent/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        Ok(Self { client, idle_timeout })
    }

    /// JSON 본문을 POST 하고 SSE 이벤트를 `on_event` 에 차례로 넘긴다.
    pub async fn post_sse(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(SseEvent) -> Result<Flow, ProviderError> + Send,
    ) -> Result<(), ProviderError> {
        let mut builder = self.client.post(url).json(body).header("accept", "text/event-stream");
        for (k, v) in headers {
            builder = builder.header(k, v);
        }
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            r = builder.send() => r.map_err(|e| ProviderError::Network(describe(&e)))?,
        };
        let status = resp.status();
        if !status.is_success() {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Http {
                status: status.as_u16(),
                message: error_message(&text),
                retry_after,
            });
        }

        let mut stream = resp.bytes_stream();
        let mut parser = SseParser::new();
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                n = tokio::time::timeout(self.idle_timeout, stream.next()) => n,
            };
            let chunk = match next {
                Err(_) => {
                    return Err(ProviderError::Stream(format!(
                        "{}초 동안 스트림 응답이 없습니다",
                        self.idle_timeout.as_secs()
                    )));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(ProviderError::Stream(describe(&e))),
                Ok(Some(Ok(bytes))) => bytes,
            };
            for ev in parser.push(&chunk) {
                if let Flow::Done = on_event(ev)? {
                    return Ok(());
                }
            }
        }
        if let Some(ev) = parser.finish() {
            on_event(ev)?;
        }
        Ok(())
    }
}

fn describe(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    msg
}

/// 오류 본문에서 사람이 읽을 메시지를 꺼낸다 (`{"error":{"message":...}}` 형식 공통).
pub fn error_message(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let from_json = parsed.as_ref().and_then(|v| {
        let err = v.get("error").unwrap_or(v);
        let msg = err.get("message").and_then(Value::as_str).or_else(|| err.as_str())?;
        let kind = err.get("type").and_then(Value::as_str);
        Some(match kind {
            Some(k) => format!("{k}: {msg}"),
            None => msg.to_string(),
        })
    });
    from_json.unwrap_or_else(|| {
        let trimmed = body.trim();
        if trimmed.chars().count() > 500 {
            format!("{}…", trimmed.chars().take(500).collect::<String>())
        } else {
            trimmed.to_string()
        }
    })
}
