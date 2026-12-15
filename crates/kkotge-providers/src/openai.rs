//! OpenAI 호환 Chat Completions (`POST {base_url}/chat/completions`, 스트리밍).
//!
//! OpenAI, OpenRouter, Ollama, vLLM, llama.cpp 서버 등 같은 형식을 쓰는 서버에 공통으로 쓴다.

use std::collections::BTreeMap;

use async_trait::async_trait;
use kkotge_config::{ApiKind, ProviderConfig};
use kkotge_core::{Message, ToolCall, Usage};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::auth::{AuthSource, Credential};
use crate::http::{Flow, HttpClient};
use crate::sse::SseEvent;
use crate::{DeltaSink, ModelRequest, ModelResponse, Provider, ProviderError, StopReason, StreamDelta};

pub struct ChatCompletionsProvider {
    cfg: ProviderConfig,
    auth: AuthSource,
    http: HttpClient,
}

impl ChatCompletionsProvider {
    pub fn new(cfg: ProviderConfig, auth: AuthSource, http: HttpClient) -> Self {
        Self { cfg, auth, http }
    }
}

pub fn build_request(cfg: &ProviderConfig, req: &ModelRequest<'_>) -> Value {
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    if !req.system.is_empty() {
        messages.push(json!({"role": "system", "content": req.system}));
    }
    for m in req.messages {
        messages.push(match m {
            Message::User { content } => json!({"role": "user", "content": content}),
            Message::Assistant { content, tool_calls, .. } => {
                let mut msg = json!({"role": "assistant", "content": content.clone().unwrap_or_default()});
                if !tool_calls.is_empty() {
                    msg["tool_calls"] = tool_calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {"name": c.name, "arguments": c.arguments},
                            })
                        })
                        .collect();
                }
                msg
            }
            Message::Tool { tool_call_id, content, .. } => {
                json!({"role": "tool", "tool_call_id": tool_call_id, "content": content})
            }
        });
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(req.model));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {"name": t.name, "description": t.description, "parameters": t.parameters},
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(n) = req.max_tokens.or(cfg.default_max_tokens) {
        body.insert(cfg.max_tokens_field.clone(), json!(n));
    }
    Value::Object(body)
}

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct Accumulator {
    text: String,
    reasoning: String,
    calls: BTreeMap<u64, PartialCall>,
    finish_reason: Option<String>,
    usage: Usage,
    model: String,
    done: bool,
}

impl Accumulator {
    pub fn on_event(&mut self, ev: &SseEvent, on_delta: DeltaSink<'_>) -> Result<Flow, ProviderError> {
        let data = ev.data.trim();
        if data.is_empty() {
            return Ok(Flow::Continue);
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(Flow::Done);
        }
        let v: Value = serde_json::from_str(data).map_err(|e| ProviderError::Decode(format!("{e}: {data}")))?;
        if let Some(err) = v.get("error") {
            let message = err.get("message").and_then(Value::as_str).unwrap_or("unknown error").to_string();
            let status = err.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
            return Err(ProviderError::Http { status, message, retry_after: None });
        }
        if let Some(m) = v.get("model").and_then(Value::as_str) {
            self.model = m.to_string();
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cached = u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
            self.usage = Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
                cache_read_tokens: cached,
                cache_write_tokens: 0,
            };
        }
        let Some(choice) = v.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else {
            return Ok(Flow::Continue);
        };
        let delta = &choice["delta"];
        if let Some(t) = delta.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            self.text.push_str(t);
            on_delta(StreamDelta::Text(t.to_string()));
        }
        let reasoning = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty());
        if let Some(t) = reasoning {
            self.reasoning.push_str(t);
            on_delta(StreamDelta::Reasoning(t.to_string()));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, c) in calls.iter().enumerate() {
                let idx = c.get("index").and_then(Value::as_u64).unwrap_or(pos as u64);
                let entry = self.calls.entry(idx).or_default();
                if let Some(id) = c.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    entry.id = id.to_string();
                }
                if let Some(name) = c.pointer("/function/name").and_then(Value::as_str) {
                    entry.name.push_str(name);
                }
                if let Some(args) = c.pointer("/function/arguments").and_then(Value::as_str) {
                    entry.arguments.push_str(args);
                }
            }
        }
        if let Some(r) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(r.to_string());
        }
        Ok(Flow::Continue)
    }

    pub fn finish(self, requested_model: &str) -> Result<ModelResponse, ProviderError> {
        if !self.done && self.finish_reason.is_none() {
            return Err(ProviderError::Stream("finish_reason 없이 스트림이 끝났습니다".into()));
        }
        let tool_calls: Vec<ToolCall> = self
            .calls
            .into_iter()
            .map(|(idx, c)| ToolCall {
                id: if c.id.is_empty() { format!("call_{idx}") } else { c.id },
                name: c.name,
                arguments: c.arguments,
            })
            .collect();
        let stop = match self.finish_reason.as_deref() {
            Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::Refusal,
            Some("stop") | None => {
                if tool_calls.is_empty() {
                    StopReason::EndTurn
                } else {
                    StopReason::ToolUse
                }
            }
            Some(other) => StopReason::Other(other.to_string()),
        };
        Ok(ModelResponse {
            message: Message::Assistant {
                content: (!self.text.is_empty()).then_some(self.text),
                tool_calls,
                reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
                provider_raw: None,
            },
            stop,
            usage: self.usage,
            model: if self.model.is_empty() { requested_model.to_string() } else { self.model },
        })
    }
}

#[async_trait]
impl Provider for ChatCompletionsProvider {
    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn api(&self) -> ApiKind {
        ApiKind::ChatCompletions
    }

    async fn complete(
        &self,
        req: ModelRequest<'_>,
        on_delta: DeltaSink<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError> {
        let body = build_request(&self.cfg, &req);
        let mut headers = Vec::new();
        match self.auth.resolve().await? {
            Credential::ApiKey(k) | Credential::Bearer(k) => {
                headers.push(("authorization".to_string(), format!("Bearer {k}")))
            }
            Credential::None => {}
        }
        headers.extend(self.cfg.headers.iter().map(|(k, v)| (k.clone(), v.clone())));
        let url = format!("{}/chat/completions", self.cfg.base_url.trim_end_matches('/'));
        let mut acc = Accumulator::default();
        self.http.post_sse(&url, &headers, &body, cancel, |ev| acc.on_event(&ev, on_delta)).await?;
        acc.finish(req.model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kkotge_config::builtin_providers;

    #[test]
    fn request_uses_configured_max_tokens_field() {
        let cfg = builtin_providers().remove("openai").unwrap();
        let call = ToolCall { id: "c1".into(), name: "x".into(), arguments: "{}".into() };
        let messages = vec![
            Message::user("hi"),
            Message::Assistant { content: None, tool_calls: vec![call.clone()], reasoning: None, provider_raw: None },
            Message::tool_result(&call, "r", false),
        ];
        let req = ModelRequest {
            model: "gpt-x",
            system: "sys",
            messages: &messages,
            tools: &[],
            max_tokens: Some(100),
            history_rewritten: false,
        };
        let body = build_request(&cfg, &req);
        assert_eq!(body["max_completion_tokens"], 100);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][2]["tool_calls"][0]["function"]["arguments"], "{}");
        assert_eq!(body["messages"][3]["tool_call_id"], "c1");
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn accumulates_tool_call_fragments_and_usage() {
        let mut acc = Accumulator::default();
        let chunks = [
            json!({"model": "gpt-x", "choices": [{"delta": {"content": "Hi"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_a", "function": {"name": "read_", "arguments": "{\"pa"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "file", "arguments": "th\":1}"}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 60}}}),
        ];
        for c in chunks {
            acc.on_event(&SseEvent { event: String::new(), data: c.to_string() }, &|_| {}).unwrap();
        }
        assert!(matches!(
            acc.on_event(&SseEvent { event: String::new(), data: "[DONE]".into() }, &|_| {}),
            Ok(Flow::Done)
        ));
        let resp = acc.finish("gpt-x").unwrap();
        assert_eq!(resp.stop, StopReason::ToolUse);
        assert_eq!(resp.usage.input_tokens, 40);
        assert_eq!(resp.usage.cache_read_tokens, 60);
        let calls = resp.message.tool_calls().to_vec();
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments, "{\"path\":1}");
    }
}
