//! ChatGPT 구독(Codex 백엔드)용 Responses API 프로바이더.
//!
//! `POST {base_url}/responses` (기본 `https://chatgpt.com/backend-api/codex`), SSE 스트리밍, `store: false`.
//! 인증은 [`crate::codex_auth`] 의 ChatGPT 로그인 토큰. 요청에는 kkotge 이름을 밝힌다
//! (`originator: kkotge-agent`, Codex CLI 로 위장하지 않는다).
//!
//! 대화 재전송: `store: false` 라 서버는 이전 응답을 기억하지 않는다. 그래서 모델이 낸 출력 항목
//! (암호화된 추론 `reasoning.encrypted_content` 포함)을 [`ProviderRaw`] 에 담아 두었다가 다음 요청의
//! `input` 에 그대로 넣는다. 항목 `id` 는 서버에 저장되지 않으므로 빼고 보낸다.

use std::sync::Arc;

use async_trait::async_trait;
use kkotge_config::{ApiKind, ProviderConfig};
use kkotge_core::{Message, ProviderRaw, ToolCall, Usage};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::codex_auth::{CodexAuth, user_agent};
use crate::http::{Flow, HttpClient};
use crate::sse::SseEvent;
use crate::{DeltaSink, ModelRequest, ModelResponse, Provider, ProviderError, StopReason, StreamDelta};

pub const RAW_API: &str = "codex_responses";
const ORIGINATOR: &str = "kkotge-agent";

pub struct CodexProvider {
    cfg: ProviderConfig,
    auth: Arc<CodexAuth>,
    http: HttpClient,
}

impl CodexProvider {
    pub fn new(cfg: ProviderConfig, auth: Arc<CodexAuth>, http: HttpClient) -> Self {
        Self { cfg, auth, http }
    }
}

/// 재전송할 출력 항목에서 서버 쪽 식별자를 뺀다.
fn replay_item(item: &Value) -> Option<Value> {
    let mut item = item.as_object()?.clone();
    let kind = item.get("type").and_then(Value::as_str)?.to_string();
    if !matches!(kind.as_str(), "message" | "function_call" | "reasoning") {
        return None;
    }
    item.remove("id");
    item.remove("status");
    if kind == "reasoning" && item.get("encrypted_content").and_then(Value::as_str).is_none_or(str::is_empty) {
        return None; // 암호문 없는 추론 항목은 다시 보내도 쓸모가 없다
    }
    Some(Value::Object(item))
}

pub fn convert_input(messages: &[Message]) -> Vec<Value> {
    let mut input = Vec::new();
    for m in messages {
        match m {
            Message::User { content } => input.push(json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": content}],
            })),
            Message::Assistant { content, tool_calls, provider_raw, .. } => {
                let raw: Option<Vec<Value>> = provider_raw
                    .as_ref()
                    .filter(|r| r.api == RAW_API)
                    .and_then(|r| r.content.as_array())
                    .map(|items| items.iter().filter_map(replay_item).collect())
                    .filter(|items: &Vec<Value>| !items.is_empty());
                if let Some(items) = raw {
                    input.extend(items);
                    continue;
                }
                if let Some(text) = content.as_deref().filter(|t| !t.trim().is_empty()) {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
                for c in tool_calls {
                    input.push(
                        json!({"type": "function_call", "call_id": c.id, "name": c.name, "arguments": c.arguments}),
                    );
                }
            }
            Message::Tool { tool_call_id, content, .. } => {
                input.push(json!({"type": "function_call_output", "call_id": tool_call_id, "output": content}));
            }
        }
    }
    input
}

pub fn build_request(cfg: &ProviderConfig, req: &ModelRequest<'_>) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(req.model));
    body.insert("instructions".into(), json!(req.system));
    body.insert("input".into(), Value::Array(convert_input(req.messages)));
    body.insert("store".into(), json!(false));
    body.insert("stream".into(), json!(true));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters, "strict": false})
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!("auto"));
        body.insert("parallel_tool_calls".into(), json!(true));
    }
    let effort = cfg.effort.clone().unwrap_or_else(|| "medium".into());
    body.insert("reasoning".into(), json!({"effort": effort, "summary": "auto"}));
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    Value::Object(body)
}

#[derive(Debug, Default)]
pub struct Accumulator {
    text: String,
    reasoning: String,
    /// `output_item.done` 로 받은 완성 항목 (출력 순서대로).
    items: Vec<(u64, Value)>,
    status: Option<String>,
    incomplete_reason: Option<String>,
    usage: Usage,
    model: String,
    refusal: bool,
    last_summary_index: Option<u64>,
}

impl Accumulator {
    pub fn on_event(&mut self, ev: &SseEvent, on_delta: DeltaSink<'_>) -> Result<Flow, ProviderError> {
        let data = ev.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Flow::Continue);
        }
        let v: Value = serde_json::from_str(data).map_err(|e| ProviderError::Decode(format!("{e}: {data}")))?;
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(ev.event.as_str());
        match kind {
            "response.output_text.delta" => {
                if let Some(t) = v.get("delta").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    self.text.push_str(t);
                    on_delta(StreamDelta::Text(t.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(t) = v.get("delta").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    let idx = v.get("summary_index").and_then(Value::as_u64);
                    if self.last_summary_index.is_some() && idx != self.last_summary_index {
                        self.reasoning.push_str("\n\n");
                        on_delta(StreamDelta::Reasoning("\n\n".into()));
                    }
                    self.last_summary_index = idx;
                    self.reasoning.push_str(t);
                    on_delta(StreamDelta::Reasoning(t.to_string()));
                }
            }
            "response.refusal.delta" => self.refusal = true,
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    let idx = v.get("output_index").and_then(Value::as_u64).unwrap_or(self.items.len() as u64);
                    self.items.push((idx, item.clone()));
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                let r = &v["response"];
                self.status = r
                    .get("status")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| Some(kind.trim_start_matches("response.").to_string()));
                if let Some(m) = r.get("model").and_then(Value::as_str) {
                    self.model = m.to_string();
                }
                self.incomplete_reason =
                    r.pointer("/incomplete_details/reason").and_then(Value::as_str).map(String::from);
                if let Some(u) = r.get("usage").filter(|u| u.is_object()) {
                    let input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cached = u.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
                    self.usage = Usage {
                        input_tokens: input.saturating_sub(cached),
                        output_tokens: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                        cache_read_tokens: cached,
                        cache_write_tokens: 0,
                    };
                }
                if kind == "response.failed" {
                    let message = r
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex 응답 실패 (response.failed)")
                        .to_string();
                    let code = r.pointer("/error/code").and_then(Value::as_str).unwrap_or("");
                    let status = if code.contains("rate_limit") || code.contains("usage_limit") { 429 } else { 500 };
                    return Err(ProviderError::Http { status, message, retry_after: None });
                }
                return Ok(Flow::Done);
            }
            "error" => {
                let err = v.get("error").unwrap_or(&v);
                let message = err.get("message").and_then(Value::as_str).unwrap_or("stream error").to_string();
                let code = err.get("code").and_then(Value::as_str).unwrap_or("");
                let status = if code.contains("rate_limit") || code.contains("usage_limit") { 429 } else { 500 };
                return Err(ProviderError::Http { status, message, retry_after: None });
            }
            _ => {}
        }
        Ok(Flow::Continue)
    }

    pub fn finish(mut self, requested_model: &str) -> Result<ModelResponse, ProviderError> {
        let Some(status) = self.status else {
            return Err(ProviderError::Stream("response.completed 없이 스트림이 끝났습니다".into()));
        };
        self.items.sort_by_key(|(idx, _)| *idx);
        let items: Vec<Value> = self.items.into_iter().map(|(_, item)| item).collect();

        let mut tool_calls = Vec::new();
        let mut text = String::new();
        let mut refusal = self.refusal;
        for item in &items {
            match item.get("type").and_then(Value::as_str) {
                Some("function_call") => tool_calls.push(ToolCall {
                    id: item.get("call_id").and_then(Value::as_str).unwrap_or_default().to_string(),
                    name: item.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                    arguments: item.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                }),
                Some("message") => {
                    for part in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => {
                                text.push_str(part.get("text").and_then(Value::as_str).unwrap_or(""))
                            }
                            Some("refusal") => refusal = true,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        // 일부 백엔드는 항목 done 이벤트를 빼먹는다: 그때는 스트리밍된 글을 쓴다.
        if text.is_empty() {
            text = self.text;
        }
        for (i, c) in tool_calls.iter_mut().enumerate() {
            if c.id.is_empty() {
                c.id = format!("call_{i}");
            }
        }
        let stop = if refusal {
            StopReason::Refusal
        } else if status == "incomplete" {
            match self.incomplete_reason.as_deref() {
                Some("content_filter") => StopReason::Refusal,
                Some("max_output_tokens") | None => StopReason::MaxTokens,
                Some(other) => StopReason::Other(other.to_string()),
            }
        } else if !tool_calls.is_empty() {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        };
        let model = if self.model.is_empty() { requested_model.to_string() } else { self.model };
        Ok(ModelResponse {
            message: Message::Assistant {
                content: (!text.is_empty()).then_some(text),
                tool_calls,
                reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
                provider_raw: (!items.is_empty()).then(|| ProviderRaw {
                    api: RAW_API.into(),
                    model: model.clone(),
                    content: Value::Array(items),
                }),
            },
            stop,
            usage: self.usage,
            model,
        })
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn api(&self) -> ApiKind {
        ApiKind::CodexResponses
    }

    async fn complete(
        &self,
        req: ModelRequest<'_>,
        on_delta: DeltaSink<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError> {
        let body = build_request(&self.cfg, &req);
        let url = format!("{}/responses", self.cfg.base_url.trim_end_matches('/'));
        let mut tokens = self.auth.access().await?;
        let mut retried_auth = false;
        loop {
            let mut headers = vec![
                ("authorization".to_string(), format!("Bearer {}", tokens.access_token)),
                ("originator".to_string(), ORIGINATOR.to_string()),
                ("user-agent".to_string(), user_agent()),
            ];
            headers.extend(tokens.account_headers());
            headers.extend(self.cfg.headers.iter().map(|(k, v)| (k.clone(), v.clone())));
            let mut acc = Accumulator::default();
            match self.http.post_sse(&url, &headers, &body, cancel, |ev| acc.on_event(&ev, on_delta)).await {
                Ok(()) => return acc.finish(req.model),
                // 토큰이 서버에서 먼저 만료·폐기됐을 수 있다: 한 번만 갱신하고 다시 보낸다.
                Err(ProviderError::Http { status: 401, .. }) if !retried_auth => {
                    retried_auth = true;
                    tokens = self.auth.force_refresh(&tokens).await?;
                }
                Err(ProviderError::Http { status: 401, message, .. }) => {
                    return Err(ProviderError::Auth(format!(
                        "ChatGPT 인증 거부: {message}. `kkotge login codex` 로 다시 로그인하세요"
                    )));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kkotge_config::builtin_providers;
    use kkotge_core::ToolSpec;

    fn ev(v: Value) -> SseEvent {
        SseEvent { event: String::new(), data: v.to_string() }
    }

    #[test]
    fn request_shape_and_history_conversion() {
        let cfg = builtin_providers().remove("codex").unwrap();
        let call = ToolCall { id: "call_1".into(), name: "read_file".into(), arguments: "{\"path\":\"a\"}".into() };
        let messages = vec![
            Message::user("안녕"),
            Message::Assistant {
                content: Some("읽어 볼게요".into()),
                tool_calls: vec![call.clone()],
                reasoning: None,
                provider_raw: None,
            },
            Message::tool_result(&call, "내용", false),
        ];
        let tools =
            [ToolSpec { name: "read_file".into(), description: "d".into(), parameters: json!({"type": "object"}) }];
        let req = ModelRequest {
            model: "gpt-x",
            system: "sys",
            messages: &messages,
            tools: &tools,
            max_tokens: Some(100),
            history_rewritten: false,
        };
        let body = build_request(&cfg, &req);
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["store"], false);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["tools"][0]["name"], "read_file");
        assert!(body.get("max_output_tokens").is_none(), "Codex 백엔드는 max_output_tokens 를 받지 않는다");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[3], json!({"type": "function_call_output", "call_id": "call_1", "output": "내용"}));
    }

    #[test]
    fn raw_items_are_replayed_without_ids() {
        let raw = json!([
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "ENC"},
            {"type": "reasoning", "id": "rs_2", "summary": []},
            {"type": "function_call", "id": "fc_1", "status": "completed", "call_id": "c", "name": "n", "arguments": "{}"},
        ]);
        let messages = vec![Message::Assistant {
            content: None,
            tool_calls: vec![],
            reasoning: None,
            provider_raw: Some(ProviderRaw { api: RAW_API.into(), model: "m".into(), content: raw }),
        }];
        let input = convert_input(&messages);
        assert_eq!(input.len(), 2);
        assert_eq!(input[0], json!({"type": "reasoning", "summary": [], "encrypted_content": "ENC"}));
        assert_eq!(input[1], json!({"type": "function_call", "call_id": "c", "name": "n", "arguments": "{}"}));
        // 다른 API 의 원본은 무시하고 다시 만든다.
        let other = vec![Message::Assistant {
            content: Some("hi".into()),
            tool_calls: vec![],
            reasoning: None,
            provider_raw: Some(ProviderRaw {
                api: "anthropic_messages".into(),
                model: "m".into(),
                content: json!([{}]),
            }),
        }];
        assert_eq!(convert_input(&other)[0]["content"][0]["text"], "hi");
    }

    #[test]
    fn stream_with_reasoning_text_and_tool_call() {
        let mut acc = Accumulator::default();
        let seen = std::sync::Mutex::new(Vec::new());
        let sink = |d: StreamDelta| seen.lock().unwrap().push(d);
        let events = [
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.reasoning_summary_text.delta", "summary_index": 0, "delta": "생각"}),
            json!({"type": "response.reasoning_summary_text.delta", "summary_index": 1, "delta": "둘째"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "E"}}),
            json!({"type": "response.output_text.delta", "delta": "파일을 "}),
            json!({"type": "response.output_text.delta", "delta": "읽습니다"}),
            json!({"type": "response.output_item.done", "output_index": 2, "item": {"type": "function_call", "id": "fc", "call_id": "call_9", "name": "read_file", "arguments": "{\"path\":\"x\"}"}}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "파일을 읽습니다"}]}}),
            json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-x-2026", "usage": {"input_tokens": 100, "output_tokens": 9, "input_tokens_details": {"cached_tokens": 30}}}}),
        ];
        let mut done = false;
        for e in events {
            done = matches!(acc.on_event(&ev(e), &sink).unwrap(), Flow::Done);
        }
        assert!(done);
        let resp = acc.finish("gpt-x").unwrap();
        assert_eq!(resp.stop, StopReason::ToolUse);
        assert_eq!(resp.model, "gpt-x-2026");
        assert_eq!(resp.usage.input_tokens, 70);
        assert_eq!(resp.usage.cache_read_tokens, 30);
        let Message::Assistant { content, tool_calls, reasoning, provider_raw } = resp.message else { panic!() };
        assert_eq!(content.as_deref(), Some("파일을 읽습니다"));
        assert_eq!(reasoning.as_deref(), Some("생각\n\n둘째"));
        assert_eq!(tool_calls[0].id, "call_9");
        let raw = provider_raw.unwrap().content;
        assert_eq!(raw[1]["type"], "message", "output_index 순으로 정렬");
        assert_eq!(seen.lock().unwrap().len(), 5);
    }

    #[test]
    fn incomplete_failed_and_missing_terminal() {
        let mut acc = Accumulator::default();
        acc.on_event(&ev(json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}})), &|_| {}).unwrap();
        assert_eq!(acc.finish("m").unwrap().stop, StopReason::MaxTokens);

        let mut acc = Accumulator::default();
        let e = acc
            .on_event(&ev(json!({"type": "response.failed", "response": {"status": "failed", "error": {"code": "usage_limit_reached", "message": "한도"}}})), &|_| {})
            .unwrap_err();
        assert!(matches!(e, ProviderError::Http { status: 429, .. }));

        let mut acc = Accumulator::default();
        acc.on_event(&ev(json!({"type": "response.output_text.delta", "delta": "x"})), &|_| {}).unwrap();
        assert!(matches!(acc.finish("m"), Err(ProviderError::Stream(_))));
    }
}
