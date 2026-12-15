//! 브라우저로 보내는 JSON 형태. 내부 타입을 그대로 내보내지 않고 화면에 필요한 것만 고른다.

use kkotge_agent::TurnOutcome;
use kkotge_core::{AgentEvent, Message, Usage};
use kkotge_store::SessionMeta;
use kkotge_tools::ApprovalRequest;
use serde_json::{Value, json};

pub fn usage(u: &Usage) -> Value {
    json!({
        "input": u.total_input(),
        "cache_read": u.cache_read_tokens,
        "cache_write": u.cache_write_tokens,
        "output": u.output_tokens,
    })
}

pub fn event(ev: &AgentEvent) -> Value {
    match ev {
        AgentEvent::TextDelta(t) => json!({"type": "text", "text": t}),
        AgentEvent::ReasoningDelta(t) => json!({"type": "reasoning", "text": t}),
        AgentEvent::ModelCallEnd => json!({"type": "model_call_end"}),
        AgentEvent::ToolStart { id, name, summary } => {
            json!({"type": "tool_start", "id": id, "name": name, "summary": summary})
        }
        AgentEvent::ToolEnd { id, name, ok, preview, elapsed_ms } => {
            json!({"type": "tool_end", "id": id, "name": name, "ok": ok, "preview": preview, "elapsed_ms": elapsed_ms})
        }
        AgentEvent::Usage(u) => json!({"type": "usage", "usage": usage(u)}),
        AgentEvent::Retry { attempt, wait_secs, reason } => {
            json!({"type": "notice", "text": format!("재시도 {attempt}회째, {wait_secs}초 뒤: {reason}")})
        }
        AgentEvent::Compressed { before_tokens, after_tokens } => {
            json!({"type": "notice", "text": format!("대화 압축: ~{before_tokens} → ~{after_tokens} 토큰")})
        }
        AgentEvent::Notice(n) => json!({"type": "notice", "text": n}),
        AgentEvent::SubagentProgress { task, message } => {
            json!({"type": "subagent", "task": task, "text": message})
        }
    }
}

pub fn outcome(o: &TurnOutcome) -> &'static str {
    match o {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Interrupted => "interrupted",
        TurnOutcome::BudgetExhausted => "budget_exhausted",
        TurnOutcome::Refused => "refused",
    }
}

pub fn approval(id: u64, req: &ApprovalRequest) -> Value {
    json!({"type": "approval", "id": id, "tool": req.tool, "detail": req.detail, "reason": req.reason})
}

/// 대화 이력을 화면용으로. 도구 결과는 앞부분만 보낸다 (전체는 큰 출력일 수 있음).
pub fn messages(msgs: &[Message]) -> Vec<Value> {
    const TOOL_PREVIEW: usize = 2_000;
    msgs.iter()
        .map(|m| match m {
            Message::User { content } => json!({"role": "user", "text": content}),
            Message::Assistant { content, tool_calls, reasoning, .. } => json!({
                "role": "assistant",
                "text": content.clone().unwrap_or_default(),
                "reasoning": reasoning,
                "tool_calls": tool_calls.iter().map(|c| json!({"id": c.id, "name": c.name, "arguments": c.arguments})).collect::<Vec<_>>(),
            }),
            Message::Tool { tool_call_id, name, content, is_error } => json!({
                "role": "tool",
                "tool_call_id": tool_call_id,
                "name": name,
                "is_error": is_error,
                "text": kkotge_tools::truncate_chars(content, TOOL_PREVIEW),
            }),
        })
        .collect()
}

pub fn session_meta(m: &SessionMeta) -> Value {
    json!({
        "id": m.id,
        "title": m.title,
        "provider": m.provider,
        "model": m.model,
        "cwd": m.cwd,
        "updated_at": m.updated_at,
        "message_count": m.message_count,
        "usage": usage(&m.usage),
    })
}
