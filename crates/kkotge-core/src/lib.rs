//! kkotge-agent 의 공용 타입.
//!
//! - [`message`]: 대화 메시지와 도구 호출
//! - [`conversation`]: 불변식을 지키는 대화 이력 (시스템 프롬프트 고정, 역할 교대, 도구 호출 짝)
//! - [`tool`]: 모델에 보내는 도구 스펙과 인자 검증
//! - [`usage`]: 토큰 사용량
//! - [`event`]: 에이전트가 UI 로 내보내는 이벤트

pub mod conversation;
pub mod event;
pub mod message;
pub mod tool;
pub mod usage;

pub use conversation::{Conversation, ConversationError};
pub use event::{AgentEvent, EventTx};
pub use message::{Message, ProviderRaw, Role, ToolCall};
pub use tool::{ToolSpec, validate_args};
pub use usage::Usage;

/// 토큰 수 근사치. 정확한 토크나이저 대신 문자 수 / 4 를 쓴다.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}
