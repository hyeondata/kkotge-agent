use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 모델이 요청한 도구 호출. `arguments` 는 모델이 낸 JSON 문자열 그대로다.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl ToolCall {
    /// 인자를 엄격하게 파싱한다. 빈 문자열은 빈 객체로 본다.
    pub fn parse_arguments(&self) -> Result<Value, serde_json::Error> {
        if self.arguments.trim().is_empty() {
            return Ok(Value::Object(Default::default()));
        }
        serde_json::from_str(&self.arguments)
    }
}

/// 프로바이더가 돌려준 원본 응답 블록.
///
/// Anthropic 의 thinking 블록(서명 포함)과 fallback 블록은 다음 요청에 바이트 그대로
/// 되돌려 보내야 한다. 같은 API 종류로 보낼 때만 재사용하고, 다른 프로바이더로 바뀌면
/// `content`/`tool_calls` 로부터 다시 만든다.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderRaw {
    /// API 종류 식별자 (예: `anthropic_messages`).
    pub api: String,
    pub model: String,
    pub content: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// 대화 메시지. 시스템 프롬프트는 [`crate::Conversation`] 이 따로 보관한다.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    User {
        content: String,
    },
    Assistant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_raw: Option<ProviderRaw>,
    },
    Tool {
        tool_call_id: String,
        name: String,
        content: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Message::User { content: content.into() }
    }

    pub fn assistant_text(content: impl Into<String>) -> Self {
        Message::Assistant {
            content: Some(content.into()),
            tool_calls: Vec::new(),
            reasoning: None,
            provider_raw: None,
        }
    }

    pub fn tool_result(call: &ToolCall, content: impl Into<String>, is_error: bool) -> Self {
        Message::Tool {
            tool_call_id: call.id.clone(),
            name: call.name.clone(),
            content: content.into(),
            is_error,
        }
    }

    pub fn role(&self) -> Role {
        match self {
            Message::User { .. } => Role::User,
            Message::Assistant { .. } => Role::Assistant,
            Message::Tool { .. } => Role::Tool,
        }
    }

    /// 검색 색인과 토큰 추정에 쓰는 평문.
    pub fn text(&self) -> String {
        match self {
            Message::User { content } => content.clone(),
            Message::Assistant { content, tool_calls, .. } => {
                let mut out = content.clone().unwrap_or_default();
                for call in tool_calls {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&format!("[{}] {}", call.name, call.arguments));
                }
                out
            }
            Message::Tool { content, .. } => content.clone(),
        }
    }

    pub fn tool_calls(&self) -> &[ToolCall] {
        match self {
            Message::Assistant { tool_calls, .. } => tool_calls,
            _ => &[],
        }
    }
}
