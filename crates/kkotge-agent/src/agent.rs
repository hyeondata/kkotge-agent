//! 턴 루프.
//!
//! ```text
//! user 입력 → [압축 검사] → 모델 호출(재시도) → 도구 호출이 없으면 끝
//!                                 └→ 도구 배치 실행 → 결과 추가 → 다시 모델 호출 (반복 한도까지)
//! ```
//!
//! 중단(취소 토큰)은 어느 지점에서든 대화 불변식을 깨지 않는다: 모델 호출 중이면 부분 출력을 버리고,
//! 도구 실행 중이면 남은 호출에 "중단됨" 결과를 채운다.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::join_all;
use kkotge_config::CompressionConfig;
use kkotge_core::{AgentEvent, Conversation, ConversationError, EventTx, Message, ToolCall, Usage};
use kkotge_providers::{ModelRequest, ModelResponse, Provider, ProviderError, StopReason, StreamDelta};
use kkotge_store::{Store, StoreError};
use kkotge_tools::{ToolContext, ToolOutcome, ToolRegistry};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::compress;

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("대화 상태 오류: {0}")]
    Conversation(#[from] ConversationError),
    #[error("{0}")]
    Other(String),
}

#[derive(Clone, Debug)]
pub struct AgentSettings {
    pub max_iterations: u32,
    pub max_parallel_tools: usize,
    pub max_retries: u32,
    pub max_tokens: Option<u32>,
    pub context_window: u64,
    pub compression: CompressionConfig,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    /// 모델이 최종 답을 냈다.
    Completed,
    Interrupted,
    /// 반복 한도에 닿았다.
    BudgetExhausted,
    /// 모델 또는 안전 분류기가 거절했다.
    Refused,
}

pub struct Agent {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    pub tools: Arc<ToolRegistry>,
    pub settings: AgentSettings,
    pub store: Option<Store>,
}

/// 진행 중인 대화 하나.
pub struct Session {
    pub id: String,
    pub conversation: Conversation,
    pub tools: ToolContext,
    pub usage: Usage,
    /// 저장소에 이미 기록한 메시지 수.
    persisted: usize,
    /// 압축 뒤 저장소 전체 교체가 필요한지.
    needs_rewrite: bool,
    titled: bool,
}

impl Session {
    pub fn new(id: String, conversation: Conversation, tools: ToolContext, persisted: usize, titled: bool) -> Self {
        Self { id, conversation, tools, usage: Usage::default(), persisted, needs_rewrite: false, titled }
    }
}

fn emit(tx: &EventTx, ev: AgentEvent) {
    let _ = tx.send(ev);
}

fn is_context_overflow(e: &ProviderError) -> bool {
    let ProviderError::Http { status, message, .. } = e else { return false };
    let m = message.to_ascii_lowercase();
    (*status == 400 || *status == 413)
        && (m.contains("prompt is too long")
            || m.contains("context_length_exceeded")
            || m.contains("maximum context length")
            || m.contains("context window"))
}

impl Agent {
    pub async fn run_turn(
        &self,
        session: &mut Session,
        input: String,
        events: &EventTx,
        cancel: &CancellationToken,
    ) -> Result<TurnOutcome, AgentError> {
        // 이전 턴이 비정상 종료돼 응답 없는 도구 호출이 남았다면 먼저 채운다.
        fill_pending(&mut session.conversation, "이전 턴이 중단되어 실행되지 않았습니다");
        session.conversation.push(Message::user(input))?;
        self.persist(session).await?;

        let cx = ToolContext { cancel: cancel.clone(), events: Some(events.clone()), ..session.tools.clone() };
        let mut overflow_retry_used = false;

        for _ in 0..self.settings.max_iterations {
            if cancel.is_cancelled() {
                return Ok(TurnOutcome::Interrupted);
            }
            self.maybe_compress(session, events, cancel, false).await?;

            let resp = match self.call_model(session, events, cancel).await {
                Ok(r) => r,
                Err(ProviderError::Cancelled) => return Ok(TurnOutcome::Interrupted),
                Err(e) if is_context_overflow(&e) && !overflow_retry_used => {
                    overflow_retry_used = true;
                    emit(events, AgentEvent::Notice("컨텍스트 한도를 넘어 대화를 압축한 뒤 다시 시도합니다".into()));
                    self.maybe_compress(session, events, cancel, true).await?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            emit(events, AgentEvent::ModelCallEnd);
            self.record_usage(session, resp.usage, events).await;

            if resp.stop == StopReason::Refusal {
                session.conversation.push(Message::assistant_text("(이 요청에 대한 응답이 거절되었습니다)"))?;
                self.persist(session).await?;
                emit(events, AgentEvent::Notice("모델이 이 요청을 거절했습니다. 부분 출력은 버렸습니다".into()));
                return Ok(TurnOutcome::Refused);
            }
            if is_fallback(&self.model, &resp.model) {
                emit(
                    events,
                    AgentEvent::Notice(format!("이번 응답은 {} 모델이 처리했습니다 (서버 측 폴백)", resp.model)),
                );
            }

            let calls = resp.message.tool_calls().to_vec();
            let truncated = resp.stop == StopReason::MaxTokens;
            session.conversation.push(resp.message)?;

            if calls.is_empty() {
                self.persist(session).await?;
                if truncated {
                    emit(events, AgentEvent::Notice("응답이 max_tokens 한도에서 잘렸습니다".into()));
                }
                return Ok(TurnOutcome::Completed);
            }
            if truncated {
                // 잘린 도구 입력은 그럴듯한 부분 객체로 보일 수 있으므로 절대 실행하지 않는다.
                for call in &calls {
                    session.conversation.push(Message::tool_result(
                        call,
                        "응답이 max_tokens 에서 잘려 이 도구 호출을 실행하지 않았습니다. 더 작은 단위로 나눠 다시 호출하세요.",
                        true,
                    ))?;
                }
                self.persist(session).await?;
                continue;
            }

            let outcomes = self.run_tools(&calls, &cx, events).await;
            for (call, out) in calls.iter().zip(outcomes) {
                session.conversation.push(Message::tool_result(call, out.content, out.is_error))?;
            }
            self.persist(session).await?;
            if cancel.is_cancelled() {
                return Ok(TurnOutcome::Interrupted);
            }
        }
        emit(
            events,
            AgentEvent::Notice(format!(
                "한 턴의 모델 호출 한도({}회)에 닿아 멈췄습니다. 계속하려면 메시지를 보내세요",
                self.settings.max_iterations
            )),
        );
        Ok(TurnOutcome::BudgetExhausted)
    }

    async fn call_model(
        &self,
        session: &Session,
        events: &EventTx,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError> {
        let specs = self.tools.specs();
        let on_delta = |d: StreamDelta| match d {
            StreamDelta::Text(t) => emit(events, AgentEvent::TextDelta(t)),
            StreamDelta::Reasoning(t) => emit(events, AgentEvent::ReasoningDelta(t)),
        };
        let mut attempt = 0;
        loop {
            let req = ModelRequest {
                model: &self.model,
                system: session.conversation.system(),
                messages: session.conversation.messages(),
                tools: &specs,
                max_tokens: self.settings.max_tokens,
                history_rewritten: session.conversation.history_rewritten(),
            };
            match self.provider.complete(req, &on_delta, cancel).await {
                Ok(r) => return Ok(r),
                Err(e) if e.is_retryable() && attempt < self.settings.max_retries => {
                    attempt += 1;
                    let wait = e.retry_after().unwrap_or(2u64.pow(attempt).min(60)).min(120);
                    emit(events, AgentEvent::ModelCallEnd);
                    emit(events, AgentEvent::Retry { attempt, wait_secs: wait, reason: e.to_string() });
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// 읽기 전용 도구가 이어지면 묶어서 동시에, 나머지는 하나씩 실행한다. 결과는 호출 순서대로.
    async fn run_tools(&self, calls: &[ToolCall], cx: &ToolContext, events: &EventTx) -> Vec<ToolOutcome> {
        let mut results = Vec::with_capacity(calls.len());
        let mut i = 0;
        let sem = Arc::new(Semaphore::new(self.settings.max_parallel_tools.max(1)));
        while i < calls.len() {
            let mut j = i + 1;
            if self.tools.is_read_only(&calls[i].name) {
                while j < calls.len() && self.tools.is_read_only(&calls[j].name) {
                    j += 1;
                }
            }
            let batch = &calls[i..j];
            let futs = batch.iter().map(|call| {
                let sem = sem.clone();
                async move {
                    let _permit = sem.acquire().await.expect("semaphore open");
                    self.run_one(call, cx, events).await
                }
            });
            results.extend(join_all(futs).await);
            i = j;
        }
        results
    }

    async fn run_one(&self, call: &ToolCall, cx: &ToolContext, events: &EventTx) -> ToolOutcome {
        if cx.cancel.is_cancelled() {
            return ToolOutcome {
                content: "사용자가 중단해 실행하지 않았습니다".into(), is_error: true
            };
        }
        emit(
            events,
            AgentEvent::ToolStart { id: call.id.clone(), name: call.name.clone(), summary: self.tools.summarize(call) },
        );
        let started = Instant::now();
        let out = self.tools.execute(call, cx).await;
        emit(
            events,
            AgentEvent::ToolEnd {
                id: call.id.clone(),
                name: call.name.clone(),
                ok: !out.is_error,
                preview: kkotge_tools::truncate_chars(out.content.lines().next().unwrap_or(""), 160),
                elapsed_ms: started.elapsed().as_millis(),
            },
        );
        out
    }

    /// 임계값을 넘었거나 `force` 면 압축한다.
    pub async fn maybe_compress(
        &self,
        session: &mut Session,
        events: &EventTx,
        cancel: &CancellationToken,
        force: bool,
    ) -> Result<bool, AgentError> {
        let c = &self.settings.compression;
        let over = compress::should_compress(&session.conversation, self.settings.context_window, c.threshold);
        if !(force || (c.enabled && over)) {
            return Ok(false);
        }
        let before = session.conversation.estimate_tokens();
        let Some(result) = compress::compress(
            self.provider.as_ref(),
            &self.model,
            &session.conversation,
            c.keep_recent_messages,
            cancel,
        )
        .await
        else {
            return Ok(false);
        };
        session.conversation.replace_history(result.messages)?;
        session.needs_rewrite = true;
        self.persist(session).await?;
        let after = session.conversation.estimate_tokens();
        emit(events, AgentEvent::Compressed { before_tokens: before, after_tokens: after });
        if result.used_fallback {
            emit(events, AgentEvent::Notice("요약 모델 호출이 실패해 간단한 요약으로 압축했습니다".into()));
        }
        Ok(true)
    }

    async fn record_usage(&self, session: &mut Session, usage: Usage, events: &EventTx) {
        session.usage += usage;
        emit(events, AgentEvent::Usage(usage));
        if let Some(store) = self.store.clone() {
            let id = session.id.clone();
            let r = tokio::task::spawn_blocking(move || store.add_usage(&id, usage)).await;
            if let Ok(Err(e)) = r {
                tracing::warn!("사용량 기록 실패: {e}");
            }
        }
    }

    /// 새 메시지를 저장소에 기록한다. 압축 뒤에는 전체를 교체한다.
    pub async fn persist(&self, session: &mut Session) -> Result<(), AgentError> {
        let Some(store) = self.store.clone() else {
            session.persisted = session.conversation.len();
            return Ok(());
        };
        let id = session.id.clone();
        let messages = session.conversation.messages().to_vec();
        let rewrite = session.needs_rewrite;
        let start = session.persisted;
        let title = (!session.titled)
            .then(|| {
                messages.iter().find_map(|m| match m {
                    Message::User { content } => Some(title_from(content)),
                    _ => None,
                })
            })
            .flatten();
        tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            if rewrite {
                store.replace_messages(&id, &messages)?;
            } else if start < messages.len() {
                store.append_messages(&id, start, &messages[start..])?;
            }
            if let Some(t) = title {
                store.set_title(&id, &t)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| AgentError::Other(e.to_string()))??;
        session.persisted = session.conversation.len();
        session.needs_rewrite = false;
        session.titled = true;
        Ok(())
    }
}

/// 응답 모델이 요청 모델과 다른지. 같은 모델의 날짜 붙은 스냅샷 이름(`gpt-5` → `gpt-5-2025-08-07`)은
/// 폴백이 아니다.
fn is_fallback(requested: &str, served: &str) -> bool {
    !served.is_empty() && !served.starts_with(requested)
}

fn title_from(content: &str) -> String {
    let line = content.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    kkotge_tools::truncate_chars(line, 60)
}

fn fill_pending(conv: &mut Conversation, reason: &str) {
    for call in conv.pending_tool_calls() {
        let _ = conv.push(Message::tool_result(&call, reason, true));
    }
}

#[cfg(test)]
mod tests {
    use super::is_fallback;

    #[test]
    fn snapshot_names_are_not_fallbacks() {
        assert!(!is_fallback("gpt-5", "gpt-5-2025-08-07"));
        assert!(!is_fallback("claude-opus-5-5", "claude-opus-5-5"));
        assert!(!is_fallback("m", ""));
        assert!(is_fallback("claude-opus-5-5", "claude-sonnet-5-5"));
    }
}
