//! 컨텍스트 압축.
//!
//! 오래된 앞부분을 보조 모델 호출로 구조화된 요약으로 바꾸고, 최근 메시지는 그대로 둔다.
//! 경계는 항상 user 메시지에서 자르므로 도구 호출과 그 결과가 갈라지지 않는다.
//! 요약 호출이 실패하면 사용자 요청 목록으로 만든 결정적 요약을 쓴다.

use kkotge_core::{Conversation, Message};
use kkotge_providers::{ModelRequest, Provider};
use tokio_util::sync::CancellationToken;

const SUMMARY_PREFIX: &str = "[Summary of the earlier part of this conversation]";
const MAX_TRANSCRIPT_CHARS: usize = 400_000;
const MAX_TOOL_RESULT_CHARS: usize = 1_500;

const SUMMARY_SYSTEM: &str = "You compress a coding-agent conversation so the agent can continue the work \
without the original messages. Write a faithful, specific summary. Keep file paths, commands, error messages, \
decisions and their reasons, and anything the user explicitly asked for. Do not invent details.";

const SUMMARY_INSTRUCTIONS: &str = "Summarize the conversation above using these sections:\n\
## Goal\n## Constraints and preferences\n## Progress (done / in progress)\n## Key decisions\n\
## Relevant files and commands\n## Open problems and next steps\n\
Reply with the summary only.";

pub fn should_compress(conv: &Conversation, context_window: u64, threshold: f64) -> bool {
    conv.estimate_tokens() as f64 > context_window as f64 * threshold
}

/// 남길 꼬리의 시작 인덱스. 최근 `keep_recent` 개 이상을 남기는 user 메시지 중 가장 뒤의 것.
pub fn split_point(messages: &[Message], keep_recent: usize) -> Option<usize> {
    (1..messages.len())
        .rev()
        .filter(|&i| messages[i].role() == kkotge_core::Role::User)
        .find(|&i| messages.len() - i >= keep_recent.max(1))
}

fn transcript(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        let body = match m {
            Message::Tool { name, content, is_error, .. } => {
                let tag = if *is_error { "tool error" } else { "tool result" };
                format!("[{tag}: {name}]\n{}", kkotge_tools::head_tail(content, MAX_TOOL_RESULT_CHARS, ""))
            }
            other => format!("[{}]\n{}", other.role().as_str(), other.text()),
        };
        out.push_str(&body);
        out.push_str("\n\n");
    }
    kkotge_tools::head_tail(&out, MAX_TRANSCRIPT_CHARS, " 압축용 대화록이 길어 가운데를 생략했습니다")
}

fn fallback_summary(head: &[Message]) -> String {
    let requests: Vec<String> = head
        .iter()
        .filter_map(|m| match m {
            Message::User { content } => Some(format!("- {}", kkotge_tools::truncate_chars(content.trim(), 300))),
            _ => None,
        })
        .collect();
    let last_reply = head
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant { content: Some(c), .. } if !c.trim().is_empty() => Some(c.clone()),
            _ => None,
        })
        .unwrap_or_default();
    format!(
        "(automatic summary unavailable; this is a mechanical digest)\n## User requests so far\n{}\n\n## Last assistant reply\n{}",
        requests.join("\n"),
        kkotge_tools::truncate_chars(&last_reply, 2000)
    )
}

pub struct Compressed {
    pub messages: Vec<Message>,
    pub used_fallback: bool,
}

/// 압축한 새 메시지 목록을 만든다. 나눌 지점이 없으면 `None`.
pub async fn compress(
    provider: &dyn Provider,
    model: &str,
    conv: &Conversation,
    keep_recent: usize,
    cancel: &CancellationToken,
) -> Option<Compressed> {
    let messages = conv.messages();
    let split = split_point(messages, keep_recent)?;
    let (head, tail) = messages.split_at(split);

    let request_text = format!("<conversation>\n{}</conversation>\n\n{SUMMARY_INSTRUCTIONS}", transcript(head));
    let summary_input = [Message::user(request_text)];
    let req = ModelRequest {
        model,
        system: SUMMARY_SYSTEM,
        messages: &summary_input,
        tools: &[],
        max_tokens: Some(16_000),
        history_rewritten: false,
    };
    let (summary, used_fallback) = match provider.complete(req, &|_| {}, cancel).await {
        Ok(resp) if !resp.message.text().trim().is_empty() => (resp.message.text(), false),
        Ok(_) => (fallback_summary(head), true),
        Err(e) => {
            tracing::warn!("압축 요약 호출 실패, 결정적 요약 사용: {e}");
            (fallback_summary(head), true)
        }
    };

    let Message::User { content: first } = &tail[0] else { unreachable!("split_point 는 user 위치만 고른다") };
    let mut out = Vec::with_capacity(tail.len());
    out.push(Message::user(format!("{SUMMARY_PREFIX}\n{}\n\n---\n\n{first}", summary.trim())));
    out.extend_from_slice(&tail[1..]);
    Some(Compressed { messages: out, used_fallback })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kkotge_core::ToolCall;

    fn conv() -> Vec<Message> {
        let call = ToolCall { id: "c".into(), name: "terminal".into(), arguments: "{}".into() };
        vec![
            Message::user("u1"),
            Message::Assistant { content: None, tool_calls: vec![call.clone()], reasoning: None, provider_raw: None },
            Message::tool_result(&call, "out", false),
            Message::assistant_text("a1"),
            Message::user("u2"),
            Message::assistant_text("a2"),
            Message::user("u3"),
            Message::assistant_text("a3"),
        ]
    }

    #[test]
    fn split_lands_on_user_and_keeps_enough() {
        let m = conv();
        assert_eq!(split_point(&m, 2), Some(6));
        assert_eq!(split_point(&m, 3), Some(4));
        assert_eq!(split_point(&m, 8), None, "앞부분이 없으면 압축하지 않는다");
    }

    #[test]
    fn fallback_lists_user_requests() {
        let s = fallback_summary(&conv()[..4]);
        assert!(s.contains("- u1"));
        assert!(s.contains("a1"));
    }
}
