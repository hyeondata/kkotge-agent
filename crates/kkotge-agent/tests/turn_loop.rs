//! 스크립트된 가짜 프로바이더로 턴 루프를 검증한다.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kkotge_agent::{Agent, AgentSettings, Session, TurnOutcome};
use kkotge_config::{ApiKind, ApprovalsConfig, CompressionConfig, Home};
use kkotge_core::{AgentEvent, Conversation, Message, ToolCall, Usage};
use kkotge_providers::{DeltaSink, ModelRequest, ModelResponse, Provider, ProviderError, StopReason, StreamDelta};
use kkotge_store::{NewSession, Store};
use kkotge_tools::{ApprovalGate, ApprovalRequest, Approver, Decision, ToolContext, ToolRegistry, ToolSettings};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type Step = Box<dyn Fn(&ModelRequest<'_>) -> Result<ModelResponse, ProviderError> + Send + Sync>;

struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<usize>>,
    hang: bool,
}

impl Scripted {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self { steps: Mutex::new(steps.into()), seen: Mutex::default(), hang: false })
    }
}

#[async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        "scripted"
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
        if self.hang {
            cancel.cancelled().await;
            return Err(ProviderError::Cancelled);
        }
        self.seen.lock().unwrap().push(req.messages.len());
        let step = self.steps.lock().unwrap().pop_front().expect("스크립트가 끝났는데 또 호출됨");
        let r = step(&req)?;
        if let Some(t) = r.message.text().lines().next() {
            on_delta(StreamDelta::Text(t.to_string()));
        }
        Ok(r)
    }
}

fn reply(msg: Message, stop: StopReason) -> Step {
    Box::new(move |_| {
        Ok(ModelResponse {
            message: msg.clone(),
            stop: stop.clone(),
            usage: Usage { input_tokens: 10, output_tokens: 5, ..Default::default() },
            model: "test-model".into(),
        })
    })
}

fn calls(calls: Vec<(&str, &str, serde_json::Value)>) -> Message {
    Message::Assistant {
        content: None,
        tool_calls: calls
            .into_iter()
            .map(|(id, name, args)| ToolCall { id: id.into(), name: name.into(), arguments: args.to_string() })
            .collect(),
        reasoning: None,
        provider_raw: None,
    }
}

struct Allow;
#[async_trait]
impl Approver for Allow {
    async fn ask(&self, _: &ApprovalRequest) -> Decision {
        Decision::Once
    }
}

fn setup(dir: &Path, provider: Arc<dyn Provider>, store: Option<Store>) -> (Agent, Session) {
    let gate = ApprovalGate::new(&ApprovalsConfig::default(), Arc::new(Allow)).unwrap();
    let cx = ToolContext {
        session_id: "s1".into(),
        home: Home::new(dir.join(".home")),
        cwd: Arc::new(Mutex::new(dir.to_path_buf())),
        gate: Arc::new(gate),
        todos: Arc::default(),
        store: store.clone(),
        settings: Arc::new(ToolSettings::default()),
        web: Arc::default(),
        cancel: CancellationToken::new(),
        events: None,
    };
    let enabled: Vec<String> = ["files", "todo"].iter().map(|s| s.to_string()).collect();
    let agent = Agent {
        provider,
        model: "test-model".into(),
        tools: Arc::new(ToolRegistry::builtin(&enabled, 100_000)),
        settings: AgentSettings {
            max_iterations: 5,
            max_parallel_tools: 4,
            max_retries: 0,
            max_tokens: None,
            context_window: 200_000,
            compression: CompressionConfig::default(),
        },
        store,
    };
    let session = Session::new("s1".into(), Conversation::new("system"), cx, 0, false);
    (agent, session)
}

fn drain(rx: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut v = Vec::new();
    while let Ok(e) = rx.try_recv() {
        v.push(e);
    }
    v
}

#[tokio::test]
async fn tool_call_then_answer_is_persisted() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello world\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "second\n").unwrap();
    let provider = Scripted::new(vec![
        reply(
            calls(vec![
                ("c1", "read_file", serde_json::json!({"path": "a.txt"})),
                ("c2", "read_file", serde_json::json!({"path": "b.txt"})),
            ]),
            StopReason::ToolUse,
        ),
        Box::new(|req| {
            // 도구 결과 두 개가 호출 순서대로 들어왔는지 확인한다.
            let n = req.messages.len();
            match (&req.messages[n - 2], &req.messages[n - 1]) {
                (Message::Tool { tool_call_id: a, content, .. }, Message::Tool { tool_call_id: b, .. }) => {
                    assert_eq!((a.as_str(), b.as_str()), ("c1", "c2"));
                    assert!(content.contains("hello world"));
                }
                other => panic!("예상치 못한 메시지: {other:?}"),
            }
            Ok(ModelResponse {
                message: Message::assistant_text("파일 두 개를 읽었습니다"),
                stop: StopReason::EndTurn,
                usage: Usage::default(),
                model: "test-model".into(),
            })
        }),
    ]);
    let store = Store::open_in_memory().unwrap();
    store
        .create_session(&NewSession { id: "s1", provider: "scripted", model: "m", cwd: "/", system_prompt: "system" })
        .unwrap();
    let (agent, mut session) = setup(dir.path(), provider.clone(), Some(store.clone()));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let out = agent.run_turn(&mut session, "두 파일을 읽어줘".into(), &tx, &CancellationToken::new()).await.unwrap();
    assert_eq!(out, TurnOutcome::Completed);
    assert_eq!(session.conversation.len(), 5);
    assert_eq!(session.usage.input_tokens, 10);

    let events = drain(&mut rx);
    let starts = events.iter().filter(|e| matches!(e, AgentEvent::ToolStart { .. })).count();
    assert_eq!(starts, 2);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t.contains("읽었습니다"))));

    let stored = store.load("s1").unwrap();
    assert_eq!(stored.messages.len(), 5);
    assert_eq!(stored.meta.title.as_deref(), Some("두 파일을 읽어줘"));
}

#[tokio::test]
async fn truncated_tool_calls_are_not_executed() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Scripted::new(vec![
        reply(
            calls(vec![("c1", "write_file", serde_json::json!({"path": "x.txt", "content": "partial"}))]),
            StopReason::MaxTokens,
        ),
        reply(Message::assistant_text("나눠서 다시 할게요"), StopReason::EndTurn),
    ]);
    let (agent, mut session) = setup(dir.path(), provider, None);
    let (tx, _rx) = mpsc::unbounded_channel();
    let out = agent.run_turn(&mut session, "써줘".into(), &tx, &CancellationToken::new()).await.unwrap();
    assert_eq!(out, TurnOutcome::Completed);
    assert!(!dir.path().join("x.txt").exists(), "잘린 도구 호출이 실행되면 안 된다");
    let tool = &session.conversation.messages()[2];
    assert!(matches!(tool, Message::Tool { is_error: true, .. }));
}

#[tokio::test]
async fn refusal_discards_partial_output() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Scripted::new(vec![reply(Message::assistant_text("부분 출력"), StopReason::Refusal)]);
    let (agent, mut session) = setup(dir.path(), provider, None);
    let (tx, _rx) = mpsc::unbounded_channel();
    let out = agent.run_turn(&mut session, "질문".into(), &tx, &CancellationToken::new()).await.unwrap();
    assert_eq!(out, TurnOutcome::Refused);
    let last = session.conversation.messages().last().unwrap();
    assert!(!last.text().contains("부분 출력"));
    // 다음 턴이 정상적으로 이어질 수 있어야 한다.
    assert!(session.conversation.pending_tool_calls().is_empty());
}

#[tokio::test]
async fn budget_exhaustion_stops_the_loop() {
    let dir = tempfile::tempdir().unwrap();
    let steps: Vec<Step> = (0..5)
        .map(|i| {
            reply(
                calls(vec![(
                    Box::leak(format!("c{i}").into_boxed_str()),
                    "todo_list",
                    serde_json::json!({"todos": []}),
                )]),
                StopReason::ToolUse,
            )
        })
        .collect();
    let provider = Scripted::new(steps);
    let (agent, mut session) = setup(dir.path(), provider, None);
    let (tx, _rx) = mpsc::unbounded_channel();
    let out = agent.run_turn(&mut session, "반복".into(), &tx, &CancellationToken::new()).await.unwrap();
    assert_eq!(out, TurnOutcome::BudgetExhausted);
    // 대화는 여전히 유효하다: 다음 입력을 받을 수 있다.
    assert!(session.conversation.pending_tool_calls().is_empty());
}

#[tokio::test]
async fn cancel_during_model_call_interrupts() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(Scripted { steps: Mutex::default(), seen: Mutex::default(), hang: true });
    let (agent, mut session) = setup(dir.path(), provider, None);
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        c2.cancel();
    });
    let out = agent.run_turn(&mut session, "오래 걸리는 일".into(), &tx, &cancel).await.unwrap();
    assert_eq!(out, TurnOutcome::Interrupted);
    assert_eq!(session.conversation.len(), 1);
}

#[tokio::test]
async fn retryable_error_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Scripted::new(vec![
        Box::new(|_| Err(ProviderError::Http { status: 529, message: "overloaded".into(), retry_after: Some(0) })),
        reply(Message::assistant_text("됐다"), StopReason::EndTurn),
    ]);
    let (mut agent, mut session) = setup(dir.path(), provider.clone(), None);
    agent.settings.max_retries = 2;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let out = agent.run_turn(&mut session, "hi".into(), &tx, &CancellationToken::new()).await.unwrap();
    assert_eq!(out, TurnOutcome::Completed);
    assert!(drain(&mut rx).iter().any(|e| matches!(e, AgentEvent::Retry { attempt: 1, .. })));
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
}
