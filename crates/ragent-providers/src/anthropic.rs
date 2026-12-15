//! Anthropic Messages API (`POST /v1/messages`, 스트리밍).
//!
//! 지키는 규칙:
//! - `anthropic-version: 2026-10-21`. 이 버전에서는 `temperature`/`top_p`/`top_k` 를 보내지 않는다.
//! - 응답의 원본 content 블록(thinking + signature, fallback 포함)을 [`ProviderRaw`] 로 보관했다가
//!   다음 요청에 그대로 되돌려 보낸다. thinking 블록을 직접 지우거나 고치지 않는다.
//! - 압축으로 이력이 바뀐 대화는 `block_binding.prefix_mismatch_behavior = "drop_block"` 을 보내
//!   더는 맞지 않는 thinking 블록을 서버가 버리게 한다.
//! - 도구에는 `eager_input_streaming: true` 를 켠다. 그래서 도구 입력은 서버가 검증하지 않으며,
//!   에이전트가 실행 전에 직접 검증한다.
//! - 서버 측 거절 폴백 이후에는 마지막 `fallback` 블록 앞의 thinking / tool_use 블록을 되돌려
//!   보내지 않고, `fallback` 블록은 제자리에 둔다.
//! - 캐시 브레이크포인트: 시스템 프롬프트 끝 + 요청 최상위 `cache_control` (마지막 블록 자동 배치).

use std::collections::BTreeMap;

use async_trait::async_trait;
use ragent_config::{ApiKind, ProviderConfig, ThinkingMode};
use ragent_core::{Message, ProviderRaw, ToolCall, Usage};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::auth::{AuthSource, Credential};
use crate::http::{Flow, HttpClient};
use crate::sse::SseEvent;
use crate::{DeltaSink, ModelRequest, ModelResponse, Provider, ProviderError, StopReason, StreamDelta};

pub const API_VERSION: &str = "2026-10-21";
pub const BETA_SERVER_FALLBACK: &str = "server-side-fallback-2026-07-01";
pub const BETA_THINKING_BINDING: &str = "thinking-binding-controls-2026-08-01";
const RAW_API: &str = "anthropic_messages";
const DEFAULT_MAX_TOKENS: u32 = 64_000;

pub struct AnthropicProvider {
    cfg: ProviderConfig,
    auth: AuthSource,
    http: HttpClient,
}

impl AnthropicProvider {
    pub fn new(cfg: ProviderConfig, auth: AuthSource, http: HttpClient) -> Self {
        Self { cfg, auth, http }
    }
}

/// 요청 본문과 필요한 beta 헤더 값을 만든다.
pub fn build_request(cfg: &ProviderConfig, req: &ModelRequest<'_>) -> (Value, Vec<&'static str>) {
    let mut betas = Vec::new();
    let mut cache = json!({"type": "ephemeral"});
    if let Some(ttl) = &cfg.cache_ttl {
        cache["ttl"] = json!(ttl);
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(req.model));
    body.insert(
        "max_tokens".into(),
        json!(req.max_tokens.or(cfg.default_max_tokens).unwrap_or(DEFAULT_MAX_TOKENS)),
    );
    body.insert("stream".into(), json!(true));
    if !req.system.is_empty() {
        body.insert(
            "system".into(),
            json!([{"type": "text", "text": req.system, "cache_control": cache.clone()}]),
        );
    }
    body.insert("messages".into(), Value::Array(convert_messages(req.messages)));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                    "eager_input_streaming": true,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if cfg.thinking == ThinkingMode::Adaptive {
        let mut thinking = json!({"type": "adaptive"});
        if let Some(display) = &cfg.thinking_display {
            thinking["display"] = json!(display);
        }
        if req.history_rewritten {
            thinking["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
            betas.push(BETA_THINKING_BINDING);
        }
        body.insert("thinking".into(), thinking);
    }
    if let Some(effort) = &cfg.effort {
        body.insert("output_config".into(), json!({"effort": effort}));
    }
    if let Some(fallbacks) = &cfg.server_fallbacks {
        body.insert("fallbacks".into(), json!(fallbacks));
        betas.push(BETA_SERVER_FALLBACK);
    }
    body.insert("cache_control".into(), cache);
    (Value::Object(body), betas)
}

/// 대화를 Anthropic 메시지로 바꾼다. 같은 역할이 이어지면 블록을 한 메시지로 합친다
/// (도구 결과 여러 개는 반드시 한 user 메시지에 들어가야 한다).
pub fn convert_messages(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for m in messages {
        let (role, blocks) = match m {
            Message::User { content } => ("user", vec![json!({"type": "text", "text": non_empty(content)})]),
            Message::Assistant { content, tool_calls, provider_raw, .. } => {
                let raw = provider_raw
                    .as_ref()
                    .filter(|r| r.api == RAW_API)
                    .and_then(|r| r.content.as_array().cloned())
                    .filter(|blocks| !blocks.is_empty());
                let blocks = raw.unwrap_or_else(|| {
                    let mut blocks = Vec::new();
                    if let Some(text) = content.as_deref().filter(|t| !t.trim().is_empty()) {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    for call in tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.name,
                            "input": object_or_empty(call.parse_arguments().ok()),
                        }));
                    }
                    if blocks.is_empty() {
                        blocks.push(json!({"type": "text", "text": "(no content)"}));
                    }
                    blocks
                });
                ("assistant", blocks)
            }
            Message::Tool { tool_call_id, content, is_error, .. } => {
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": non_empty(content),
                });
                if *is_error {
                    block["is_error"] = json!(true);
                }
                ("user", vec![block])
            }
        };
        match out.last_mut() {
            Some((last_role, last_blocks)) if *last_role == role => last_blocks.extend(blocks),
            _ => out.push((role, blocks)),
        }
    }
    out.into_iter().map(|(role, content)| json!({"role": role, "content": content})).collect()
}

fn non_empty(s: &str) -> &str {
    if s.trim().is_empty() { "(empty)" } else { s }
}

fn object_or_empty(v: Option<Value>) -> Value {
    match v {
        Some(v @ Value::Object(_)) => v,
        _ => json!({}),
    }
}

/// 스트림 이벤트를 모아 최종 응답을 만든다.
#[derive(Debug, Default)]
pub struct Accumulator {
    blocks: BTreeMap<usize, Value>,
    partial_json: BTreeMap<usize, String>,
    usage: Usage,
    stop_reason: Option<String>,
    model: String,
    finished: bool,
}

impl Accumulator {
    pub fn on_event(&mut self, ev: &SseEvent, on_delta: DeltaSink<'_>) -> Result<Flow, ProviderError> {
        if ev.data.is_empty() {
            return Ok(Flow::Continue);
        }
        let v: Value = serde_json::from_str(&ev.data)
            .map_err(|e| ProviderError::Decode(format!("{e}: {}", ev.data)))?;
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(ev.event.as_str());
        match kind {
            "message_start" => {
                let msg = &v["message"];
                if let Some(m) = msg.get("model").and_then(Value::as_str) {
                    self.model = m.to_string();
                }
                self.read_usage(&msg["usage"]);
            }
            "content_block_start" => {
                let idx = index(&v)?;
                let block = v["content_block"].clone();
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    self.partial_json.insert(idx, String::new());
                }
                self.blocks.insert(idx, block);
            }
            "content_block_delta" => {
                let idx = index(&v)?;
                let delta = &v["delta"];
                let block = self.blocks.entry(idx).or_insert_with(|| json!({"type": "text", "text": ""}));
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let t = delta["text"].as_str().unwrap_or_default();
                        append(block, "text", t);
                        on_delta(StreamDelta::Text(t.to_string()));
                    }
                    Some("thinking_delta") => {
                        let t = delta["thinking"].as_str().unwrap_or_default();
                        append(block, "thinking", t);
                        on_delta(StreamDelta::Reasoning(t.to_string()));
                    }
                    Some("signature_delta") => {
                        block["signature"] = delta["signature"].clone();
                    }
                    Some("input_json_delta") => {
                        let part = delta["partial_json"].as_str().unwrap_or_default();
                        self.partial_json.entry(idx).or_default().push_str(part);
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {}
            "message_delta" => {
                if let Some(r) = v["delta"].get("stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(r.to_string());
                }
                self.read_usage(&v["usage"]);
            }
            "message_stop" => {
                self.finished = true;
                return Ok(Flow::Done);
            }
            "error" => {
                let err = &v["error"];
                let etype = err.get("type").and_then(Value::as_str).unwrap_or("error");
                let msg = err.get("message").and_then(Value::as_str).unwrap_or_default();
                let status = match etype {
                    "overloaded_error" => 529,
                    "rate_limit_error" => 429,
                    "api_error" => 500,
                    "invalid_request_error" => 400,
                    "authentication_error" => 401,
                    _ => 500,
                };
                return Err(ProviderError::Http {
                    status,
                    message: format!("{etype}: {msg}"),
                    retry_after: None,
                });
            }
            _ => {}
        }
        Ok(Flow::Continue)
    }

    fn read_usage(&mut self, u: &Value) {
        let get = |k: &str| u.get(k).and_then(Value::as_u64);
        if let Some(n) = get("input_tokens") {
            self.usage.input_tokens = n;
        }
        if let Some(n) = get("output_tokens") {
            self.usage.output_tokens = n;
        }
        if let Some(n) = get("cache_read_input_tokens") {
            self.usage.cache_read_tokens = n;
        }
        if let Some(n) = get("cache_creation_input_tokens") {
            self.usage.cache_write_tokens = n;
        }
    }

    pub fn finish(mut self, requested_model: &str) -> Result<ModelResponse, ProviderError> {
        if !self.finished && self.stop_reason.is_none() {
            return Err(ProviderError::Stream("message_stop 전에 스트림이 끝났습니다".into()));
        }
        // 도구 입력 확정: 부분 JSON 을 엄격하게 파싱한다. 실패하면 원문을 그대로 두어
        // 에이전트가 오류 결과를 돌려주게 하고, 재전송용 블록에는 빈 객체를 넣는다.
        let mut raw_args: BTreeMap<usize, String> = BTreeMap::new();
        for (idx, partial) in std::mem::take(&mut self.partial_json) {
            let Some(block) = self.blocks.get_mut(&idx) else { continue };
            if partial.is_empty() {
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                raw_args.insert(idx, input.to_string());
                block["input"] = object_or_empty(Some(input));
            } else {
                block["input"] = object_or_empty(serde_json::from_str(&partial).ok());
                raw_args.insert(idx, partial);
            }
        }

        let ordered: Vec<(usize, Value)> = std::mem::take(&mut self.blocks).into_iter().collect();
        let boundary = ordered
            .iter()
            .rposition(|(_, b)| b.get("type").and_then(Value::as_str) == Some("fallback"));
        let kept: Vec<(usize, Value)> = ordered
            .into_iter()
            .enumerate()
            .filter(|(pos, (_, b))| match boundary {
                Some(fb) if *pos < fb => b.get("type").and_then(Value::as_str) == Some("text"),
                _ => true,
            })
            .map(|(_, ib)| ib)
            .collect();

        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = Vec::new();
        for (idx, b) in &kept {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => text.push_str(b["text"].as_str().unwrap_or_default()),
                Some("thinking") => reasoning.push_str(b["thinking"].as_str().unwrap_or_default()),
                Some("tool_use") => tool_calls.push(ToolCall {
                    id: b["id"].as_str().unwrap_or_default().to_string(),
                    name: b["name"].as_str().unwrap_or_default().to_string(),
                    arguments: raw_args.get(idx).cloned().unwrap_or_else(|| "{}".into()),
                }),
                _ => {}
            }
        }
        let stop = match self.stop_reason.as_deref() {
            Some("end_turn") | Some("stop_sequence") | None => StopReason::EndTurn,
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens") | Some("model_context_window_exceeded") => StopReason::MaxTokens,
            Some("refusal") => StopReason::Refusal,
            Some(other) => StopReason::Other(other.to_string()),
        };
        let model = if self.model.is_empty() { requested_model.to_string() } else { self.model };
        let content: Vec<Value> = kept.into_iter().map(|(_, b)| b).collect();
        Ok(ModelResponse {
            message: Message::Assistant {
                content: (!text.is_empty()).then_some(text),
                tool_calls,
                reasoning: (!reasoning.is_empty()).then_some(reasoning),
                provider_raw: Some(ProviderRaw {
                    api: RAW_API.into(),
                    model: model.clone(),
                    content: Value::Array(content),
                }),
            },
            stop,
            usage: self.usage,
            model,
        })
    }
}

fn index(v: &Value) -> Result<usize, ProviderError> {
    v.get("index")
        .and_then(Value::as_u64)
        .map(|i| i as usize)
        .ok_or_else(|| ProviderError::Decode(format!("index 없는 블록 이벤트: {v}")))
}

fn append(block: &mut Value, field: &str, text: &str) {
    let cur = block.get(field).and_then(Value::as_str).unwrap_or_default();
    block[field] = Value::String(format!("{cur}{text}"));
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn api(&self) -> ApiKind {
        ApiKind::AnthropicMessages
    }

    async fn complete(
        &self,
        req: ModelRequest<'_>,
        on_delta: DeltaSink<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError> {
        let (body, betas) = build_request(&self.cfg, &req);
        let mut headers = vec![("anthropic-version".to_string(), API_VERSION.to_string())];
        match self.auth.resolve().await? {
            Credential::ApiKey(k) => headers.push(("x-api-key".into(), k)),
            Credential::Bearer(t) => headers.push(("authorization".into(), format!("Bearer {t}"))),
            Credential::None => {}
        }
        if !betas.is_empty() {
            headers.push(("anthropic-beta".into(), betas.join(",")));
        }
        headers.extend(self.cfg.headers.iter().map(|(k, v)| (k.clone(), v.clone())));

        let url = format!("{}/v1/messages", self.cfg.base_url.trim_end_matches('/'));
        let mut acc = Accumulator::default();
        self.http.post_sse(&url, &headers, &body, cancel, |ev| acc.on_event(&ev, on_delta)).await?;
        acc.finish(req.model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ragent_config::builtin_providers;
    use ragent_core::ToolSpec;
    use std::sync::Mutex;

    fn cfg() -> ProviderConfig {
        builtin_providers().remove("anthropic").unwrap()
    }

    fn call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "read_file".into(), arguments: r#"{"path":"a"}"#.into() }
    }

    #[test]
    fn request_shape_and_betas() {
        let messages = vec![
            Message::user("hi"),
            Message::Assistant {
                content: Some("checking".into()),
                tool_calls: vec![call("t1"), call("t2")],
                reasoning: None,
                provider_raw: None,
            },
            Message::tool_result(&call("t1"), "one", false),
            Message::tool_result(&call("t2"), "two", true),
            Message::user("steer"),
        ];
        let tools = vec![ToolSpec {
            name: "read_file".into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        }];
        let req = ModelRequest {
            model: "claude-opus-5-5",
            system: "sys",
            messages: &messages,
            tools: &tools,
            max_tokens: None,
            history_rewritten: false,
        };
        let (body, betas) = build_request(&cfg(), &req);
        assert_eq!(betas, vec![BETA_SERVER_FALLBACK]);
        assert_eq!(body["max_tokens"], 64_000);
        assert_eq!(body["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert_eq!(body["fallbacks"], "default");
        assert!(body.get("temperature").is_none());
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "도구 결과 2개와 steer 가 한 user 메시지로 합쳐져야 함");
        let last = msgs[2]["content"].as_array().unwrap();
        assert_eq!(last[0]["type"], "tool_result");
        assert_eq!(last[1]["is_error"], true);
        assert_eq!(last[2]["text"], "steer");
        assert_eq!(msgs[1]["content"][1]["input"], json!({"path": "a"}));

        let rewritten = ModelRequest { history_rewritten: true, ..req };
        let (body, betas) = build_request(&cfg(), &rewritten);
        assert!(betas.contains(&BETA_THINKING_BINDING));
        assert_eq!(body["thinking"]["block_binding"]["prefix_mismatch_behavior"], "drop_block");
    }

    #[test]
    fn raw_blocks_are_replayed_verbatim() {
        let raw = json!([
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "text", "text": "hi"}
        ]);
        let messages = vec![
            Message::user("q"),
            Message::Assistant {
                content: Some("hi".into()),
                tool_calls: vec![],
                reasoning: None,
                provider_raw: Some(ProviderRaw { api: RAW_API.into(), model: "m".into(), content: raw.clone() }),
            },
        ];
        assert_eq!(convert_messages(&messages)[1]["content"], raw);
    }

    fn feed(acc: &mut Accumulator, events: &[Value]) -> Vec<StreamDelta> {
        let seen = Mutex::new(Vec::new());
        let sink = |d: StreamDelta| seen.lock().unwrap().push(d);
        for e in events {
            let ev = SseEvent { event: e["type"].as_str().unwrap().into(), data: e.to_string() };
            acc.on_event(&ev, &sink).unwrap();
        }
        seen.into_inner().unwrap()
    }

    #[test]
    fn accumulates_text_thinking_and_tool_use() {
        let mut acc = Accumulator::default();
        let deltas = feed(
            &mut acc,
            &[
                json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 10, "cache_read_input_tokens": 90, "cache_creation_input_tokens": 0, "output_tokens": 1}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG"}}),
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Let me look."}}),
                json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}}),
                json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"pa"}}),
                json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "th\":\"a.txt\"}"}}),
                json!({"type": "content_block_stop", "index": 2}),
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 42}}),
                json!({"type": "message_stop"}),
            ],
        );
        assert_eq!(
            deltas,
            vec![StreamDelta::Reasoning("hmm".into()), StreamDelta::Text("Let me look.".into())]
        );
        let resp = acc.finish("claude-opus-5-5").unwrap();
        assert_eq!(resp.stop, StopReason::ToolUse);
        assert_eq!(resp.usage, Usage { input_tokens: 10, output_tokens: 42, cache_read_tokens: 90, cache_write_tokens: 0 });
        let Message::Assistant { content, tool_calls, reasoning, provider_raw } = resp.message else { panic!() };
        assert_eq!(content.as_deref(), Some("Let me look."));
        assert_eq!(reasoning.as_deref(), Some("hmm"));
        assert_eq!(tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
        let raw = provider_raw.unwrap().content;
        assert_eq!(raw[0]["signature"], "SIG");
        assert_eq!(raw[2]["input"], json!({"path": "a.txt"}));
    }

    #[test]
    fn invalid_tool_json_is_kept_raw_for_error_reporting() {
        let mut acc = Accumulator::default();
        feed(
            &mut acc,
            &[
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t", "name": "x", "input": {}}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"a\": "}}),
                json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 5}}),
                json!({"type": "message_stop"}),
            ],
        );
        let resp = acc.finish("m").unwrap();
        assert_eq!(resp.stop, StopReason::MaxTokens);
        let Message::Assistant { tool_calls, provider_raw, .. } = resp.message else { panic!() };
        assert!(tool_calls[0].parse_arguments().is_err());
        assert_eq!(provider_raw.unwrap().content[0]["input"], json!({}));
    }

    #[test]
    fn blocks_before_fallback_boundary_are_pruned() {
        let mut acc = Accumulator::default();
        feed(
            &mut acc,
            &[
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "x", "signature": "s"}}),
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": "partial "}}),
                json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "early", "name": "x", "input": {}}}),
                json!({"type": "content_block_start", "index": 3, "content_block": {"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}}),
                json!({"type": "content_block_start", "index": 4, "content_block": {"type": "text", "text": "rest"}}),
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {}}),
                json!({"type": "message_stop"}),
            ],
        );
        let resp = acc.finish("m").unwrap();
        let Message::Assistant { content, tool_calls, provider_raw, .. } = resp.message else { panic!() };
        let types: Vec<String> = provider_raw.unwrap().content.as_array().unwrap().iter()
            .map(|b| b["type"].as_str().unwrap().to_string()).collect();
        assert_eq!(types, vec!["text", "fallback", "text"]);
        assert!(tool_calls.is_empty());
        assert_eq!(content.as_deref(), Some("partial rest"));
    }

    #[test]
    fn stream_error_event_maps_to_http_error() {
        let mut acc = Accumulator::default();
        let ev = SseEvent {
            event: "error".into(),
            data: json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}).to_string(),
        };
        let err = acc.on_event(&ev, &|_| {}).err().unwrap();
        assert!(err.is_retryable());
    }
}
