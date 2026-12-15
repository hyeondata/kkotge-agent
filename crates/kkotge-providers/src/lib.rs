//! 모델 프로바이더.
//!
//! 모든 프로바이더는 [`Provider::complete`] 하나로 스트리밍 호출을 하고, 텍스트 조각은
//! 콜백으로 흘려보내며, 끝나면 정규화된 [`ModelResponse`] 를 돌려준다.
//!
//! - [`anthropic`]: Anthropic Messages API
//! - [`openai`]: OpenAI 호환 Chat Completions
//! - [`codex`]: ChatGPT 구독(Codex 백엔드) Responses API, 로그인은 [`codex_auth`]
//! - [`sse`]: Server-Sent Events 파서
//! - [`auth`]: API 키 / 토큰 해석

pub mod anthropic;
pub mod auth;
pub mod codex;
pub mod codex_auth;
pub mod http;
pub mod openai;
pub mod sse;

use std::sync::Arc;

use async_trait::async_trait;
use kkotge_config::{ApiKind, ProviderConfig, Secrets};
use kkotge_core::{Message, ToolSpec, Usage};
use tokio_util::sync::CancellationToken;

/// 한 번의 모델 호출 입력.
#[derive(Clone, Copy, Debug)]
pub struct ModelRequest<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub max_tokens: Option<u32>,
    /// 압축으로 이력이 바뀐 대화인지. Anthropic 에서 thinking 블록 처리 방식을 바꾼다.
    pub history_rewritten: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    /// 응답이 max_tokens 에서 잘렸다. 이 턴의 도구 호출은 실행하면 안 된다.
    MaxTokens,
    /// 모델 또는 안전 분류기가 거절했다. 부분 출력은 버리고 도구도 실행하지 않는다.
    Refusal,
    Other(String),
}

/// 정규화된 응답. `message` 는 항상 [`Message::Assistant`] 다.
#[derive(Clone, Debug)]
pub struct ModelResponse {
    pub message: Message,
    pub stop: StopReason,
    pub usage: Usage,
    /// 실제로 응답한 모델 (서버 측 폴백이면 요청한 모델과 다를 수 있다).
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamDelta {
    Text(String),
    Reasoning(String),
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ProviderError {
    #[error("인증 정보가 없습니다: {0}")]
    Auth(String),
    #[error("HTTP {status}: {message}")]
    Http { status: u16, message: String, retry_after: Option<u64> },
    #[error("네트워크 오류: {0}")]
    Network(String),
    #[error("스트림 오류: {0}")]
    Stream(String),
    #[error("응답 해석 오류: {0}")]
    Decode(String),
    #[error("취소됨")]
    Cancelled,
}

impl ProviderError {
    pub fn is_retryable(&self) -> bool {
        match self {
            ProviderError::Http { status, .. } => {
                matches!(status, 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529)
            }
            ProviderError::Network(_) | ProviderError::Stream(_) => true,
            ProviderError::Auth(_) | ProviderError::Decode(_) | ProviderError::Cancelled => false,
        }
    }

    pub fn retry_after(&self) -> Option<u64> {
        match self {
            ProviderError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

pub type DeltaSink<'a> = &'a (dyn Fn(StreamDelta) + Send + Sync);

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn api(&self) -> ApiKind;
    async fn complete(
        &self,
        req: ModelRequest<'_>,
        on_delta: DeltaSink<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError>;
}

/// 설정으로 프로바이더를 만든다.
pub fn build_provider(
    cfg: ProviderConfig,
    secrets: Secrets,
    stream_idle_timeout: std::time::Duration,
) -> Result<Arc<dyn Provider>, ProviderError> {
    let http = http::HttpClient::new(stream_idle_timeout)?;
    let auth = auth::AuthSource::new(&cfg, secrets);
    Ok(match cfg.api {
        ApiKind::AnthropicMessages => Arc::new(anthropic::AnthropicProvider::new(cfg, auth, http)),
        ApiKind::ChatCompletions => Arc::new(openai::ChatCompletionsProvider::new(cfg, auth, http)),
        ApiKind::CodexResponses => {
            let path = cfg.oauth_file.clone().ok_or_else(|| {
                ProviderError::Auth("codex 프로바이더에 토큰 파일 경로가 없습니다 (oauth_file)".into())
            })?;
            Arc::new(codex::CodexProvider::new(cfg, Arc::new(codex_auth::CodexAuth::new(path)), http))
        }
    })
}
