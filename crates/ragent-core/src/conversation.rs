use std::collections::HashSet;

use crate::message::{Message, Role, ToolCall};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConversationError {
    #[error("첫 메시지는 user 여야 합니다 (받은 역할: {0})")]
    FirstNotUser(&'static str),
    #[error("{prev} 다음에 {next} 가 올 수 없습니다")]
    BadTransition { prev: &'static str, next: &'static str },
    #[error("응답되지 않은 도구 호출이 남아 있습니다: {0:?}")]
    PendingToolCalls(Vec<String>),
    #[error("알 수 없거나 이미 응답한 도구 호출 id: {0}")]
    UnknownToolCall(String),
}

/// 대화 이력.
///
/// 지키는 불변식:
/// 1. 시스템 프롬프트는 생성 후 바뀌지 않는다 (프롬프트 캐시 접두가 깨지지 않게).
/// 2. 첫 메시지는 user, 역할은 user → assistant → (tool* → user | assistant) 순서로 흐른다.
/// 3. assistant 의 도구 호출은 다음 메시지들에서 정확히 한 번씩 응답된다.
/// 4. 이력을 통째로 바꾸는 길은 [`Conversation::replace_history`] (압축) 하나뿐이다.
#[derive(Clone, Debug)]
pub struct Conversation {
    system: String,
    messages: Vec<Message>,
    rewritten: bool,
}

impl Conversation {
    pub fn new(system: impl Into<String>) -> Self {
        Self { system: system.into(), messages: Vec::new(), rewritten: false }
    }

    /// 저장소에서 복원할 때 쓴다. 메시지 순서를 검증한다.
    pub fn from_parts(
        system: impl Into<String>,
        messages: Vec<Message>,
        rewritten: bool,
    ) -> Result<Self, ConversationError> {
        let mut conv = Self::new(system);
        for m in messages {
            conv.push(m)?;
        }
        conv.rewritten = rewritten;
        Ok(conv)
    }

    pub fn system(&self) -> &str {
        &self.system
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// 압축으로 이력이 한 번이라도 바뀌었는지. 프로바이더가 thinking 블록 처리 방식을 고를 때 쓴다.
    pub fn history_rewritten(&self) -> bool {
        self.rewritten
    }

    /// 마지막 assistant 메시지의 도구 호출 중 아직 응답이 없는 것.
    pub fn pending_tool_calls(&self) -> Vec<ToolCall> {
        let Some(idx) = self.messages.iter().rposition(|m| m.role() == Role::Assistant) else {
            return Vec::new();
        };
        let answered: HashSet<&str> = self.messages[idx + 1..]
            .iter()
            .filter_map(|m| match m {
                Message::Tool { tool_call_id, .. } => Some(tool_call_id.as_str()),
                _ => None,
            })
            .collect();
        self.messages[idx]
            .tool_calls()
            .iter()
            .filter(|c| !answered.contains(c.id.as_str()))
            .cloned()
            .collect()
    }

    /// 메시지를 추가한다. 연속된 user 메시지는 하나로 합친다.
    pub fn push(&mut self, message: Message) -> Result<(), ConversationError> {
        let next = message.role();
        let Some(last) = self.messages.last() else {
            if next != Role::User {
                return Err(ConversationError::FirstNotUser(next.as_str()));
            }
            self.messages.push(message);
            return Ok(());
        };
        let prev = last.role();
        let pending = self.pending_tool_calls();
        match (prev, next) {
            (Role::User, Role::User) => {
                if let (Message::User { content: a }, Message::User { content: b }) =
                    (self.messages.last_mut().expect("checked"), message)
                {
                    a.push_str("\n\n");
                    a.push_str(&b);
                }
                return Ok(());
            }
            (Role::User, Role::Assistant) => {}
            (Role::Assistant | Role::Tool, Role::Tool) => {
                let Message::Tool { tool_call_id, .. } = &message else { unreachable!() };
                if !pending.iter().any(|c| &c.id == tool_call_id) {
                    return Err(ConversationError::UnknownToolCall(tool_call_id.clone()));
                }
            }
            (Role::Assistant | Role::Tool, Role::User | Role::Assistant) => {
                if !pending.is_empty() {
                    return Err(ConversationError::PendingToolCalls(
                        pending.into_iter().map(|c| c.id).collect(),
                    ));
                }
                if prev == Role::Assistant && next == Role::Assistant {
                    return Err(ConversationError::BadTransition { prev: "assistant", next: "assistant" });
                }
                if prev == Role::Tool && next == Role::User {
                    // /steer: 도구 결과 직후 사용자가 끼어드는 경우. 허용한다.
                }
            }
            (Role::User, Role::Tool) => {
                return Err(ConversationError::BadTransition { prev: "user", next: "tool" });
            }
        }
        self.messages.push(message);
        Ok(())
    }

    /// 압축 전용: 이력을 새 메시지 목록으로 바꾼다. 시스템 프롬프트는 그대로 둔다.
    pub fn replace_history(&mut self, messages: Vec<Message>) -> Result<(), ConversationError> {
        let rebuilt = Self::from_parts(self.system.clone(), messages, true)?;
        self.messages = rebuilt.messages;
        self.rewritten = true;
        Ok(())
    }

    pub fn estimate_tokens(&self) -> usize {
        crate::estimate_tokens(&self.system)
            + self.messages.iter().map(|m| crate::estimate_tokens(&m.text()) + 4).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "t".into(), arguments: "{}".into() }
    }

    fn assistant_calls(ids: &[&str]) -> Message {
        Message::Assistant {
            content: None,
            tool_calls: ids.iter().map(|i| call(i)).collect(),
            reasoning: None,
            provider_raw: None,
        }
    }

    #[test]
    fn first_message_must_be_user() {
        let mut c = Conversation::new("sys");
        assert_eq!(
            c.push(Message::assistant_text("hi")),
            Err(ConversationError::FirstNotUser("assistant"))
        );
    }

    #[test]
    fn tool_calls_must_be_answered_before_next_turn() {
        let mut c = Conversation::new("sys");
        c.push(Message::user("go")).unwrap();
        c.push(assistant_calls(&["a", "b"])).unwrap();
        c.push(Message::tool_result(&call("a"), "ok", false)).unwrap();
        assert!(matches!(
            c.push(Message::user("next")),
            Err(ConversationError::PendingToolCalls(ids)) if ids == vec!["b".to_string()]
        ));
        assert!(matches!(
            c.push(Message::tool_result(&call("a"), "dup", false)),
            Err(ConversationError::UnknownToolCall(_))
        ));
        c.push(Message::tool_result(&call("b"), "ok", false)).unwrap();
        c.push(Message::assistant_text("done")).unwrap();
        assert!(c.pending_tool_calls().is_empty());
    }

    #[test]
    fn consecutive_users_merge_and_steer_is_allowed() {
        let mut c = Conversation::new("sys");
        c.push(Message::user("a")).unwrap();
        c.push(Message::user("b")).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c.messages()[0].text(), "a\n\nb");
        c.push(assistant_calls(&["x"])).unwrap();
        c.push(Message::tool_result(&call("x"), "r", false)).unwrap();
        c.push(Message::user("steer")).unwrap();
        assert_eq!(c.len(), 4);
    }

    #[test]
    fn replace_history_keeps_system_and_marks_rewritten() {
        let mut c = Conversation::new("sys");
        c.push(Message::user("a")).unwrap();
        c.push(Message::assistant_text("b")).unwrap();
        c.replace_history(vec![Message::user("summary")]).unwrap();
        assert_eq!(c.system(), "sys");
        assert!(c.history_rewritten());
        assert_eq!(c.len(), 1);
    }
}
