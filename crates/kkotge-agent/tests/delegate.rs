//! delegate_task: 하위 에이전트가 따로 대화하고 보고만 돌려주는지, 병렬 실행과 도구 제한을 검증한다.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kkotge_agent::delegate::DelegateTool;
use kkotge_agent::{Agent, AgentSettings, Session, TurnOutcome};
use kkotge_config::{ApiKind, ApprovalsConfig, CompressionConfig, Config, Home};
use kkotge_core::{AgentEvent, Conversation, Message, ToolCall, Usage};
use kkotge_providers::{DeltaSink, ModelRequest, ModelResponse, Provider, ProviderError, StopReason};
use kkotge_tools::{ApprovalGate, ApprovalRequest, Approver, Decision, ToolContext, ToolRegistry, ToolSettings};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type Step = Box<dyn Fn(&ModelRequest<'_>) -> Message + Send + Sync>;

/// 요청마다 큐에서 응답 함수를 하나 꺼낸다. 하위 에이전트와 부모가 같은 큐를 쓴다.
struct Scripted {
    steps: Mutex<VecDeque<Step>>,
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
        _on_delta: DeltaSink<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError> {
        let step = self.steps.lock().unwrap().pop_front().expect("스크립트가 끝났는데 또 호출됨");
        let message = step(&req);
        let stop = if message.tool_calls().is_empty() { StopReason::EndTurn } else { StopReason::ToolUse };
        Ok(ModelResponse {
            message,
            stop,
            usage: Usage { input_tokens: 100, output_tokens: 10, ..Default::default() },
            model: "m".into(),
        })
    }
}

fn call(id: &str, name: &str, args: serde_json::Value) -> Message {
    Message::Assistant {
        content: None,
        tool_calls: vec![ToolCall { id: id.into(), name: name.into(), arguments: args.to_string() }],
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

fn settings() -> AgentSettings {
    AgentSettings {
        max_iterations: 5,
        max_parallel_tools: 4,
        max_retries: 0,
        max_tokens: None,
        context_window: 200_000,
        compression: CompressionConfig { enabled: false, ..Default::default() },
    }
}

fn setup(dir: &Path, steps: Vec<Step>) -> (Agent, Session) {
    let provider: Arc<dyn Provider> = Arc::new(Scripted { steps: Mutex::new(steps.into()) });
    let enabled: Vec<String> = ["files", "todo"].iter().map(|s| s.to_string()).collect();
    let child_tools = ToolRegistry::builtin(&enabled, 100_000);
    let mut tools = ToolRegistry::builtin(&enabled, 100_000);
    tools.register(Arc::new(DelegateTool {
        provider: provider.clone(),
        model: "m".into(),
        tools: Arc::new(child_tools),
        settings: settings(),
        cfg: Arc::new(Config::default()),
        home: Home::new(dir.join(".home")),
        max_concurrent: 3,
    }));
    let cx = ToolContext {
        session_id: "parent".into(),
        home: Home::new(dir.join(".home")),
        cwd: Arc::new(Mutex::new(dir.to_path_buf())),
        gate: Arc::new(ApprovalGate::new(&ApprovalsConfig::default(), Arc::new(Allow)).unwrap()),
        todos: Arc::default(),
        store: None,
        settings: Arc::new(ToolSettings::default()),
        web: Arc::default(),
        cancel: CancellationToken::new(),
        events: None,
    };
    let agent = Agent { provider, model: "m".into(), tools: Arc::new(tools), settings: settings(), store: None };
    (agent, Session::new("parent".into(), Conversation::new("parent system"), cx, 0, true))
}

fn last_tool_result(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn subagent_works_in_its_own_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let steps: Vec<Step> = vec![
        // 부모: 위임
        Box::new(|req| {
            assert!(req.tools.iter().any(|t| t.name == "delegate_task"));
            call(
                "p1",
                "delegate_task",
                json!({"tasks": [{"goal": "notes.txt 에 결과를 써라", "context": "형식: 한 줄"}]}),
            )
        }),
        // 하위: 자기 프롬프트와 도구, 목표+맥락만 받는다
        Box::new(|req| {
            assert!(req.system.starts_with("You are a subagent"));
            assert!(!req.tools.iter().any(|t| t.name == "delegate_task"), "하위 에이전트는 다시 위임할 수 없다");
            assert_eq!(req.messages.len(), 1);
            let first = req.messages[0].text();
            assert!(first.contains("notes.txt 에 결과를 써라") && first.contains("<context>\n형식: 한 줄"));
            call("c1", "write_file", json!({"path": "notes.txt", "content": "done\n"}))
        }),
        Box::new(|_| Message::assistant_text("notes.txt 에 done 을 썼습니다")),
        // 부모: 보고만 받았는지 확인
        Box::new(|req| {
            assert_eq!(req.messages.len(), 3, "하위 대화의 중간 과정이 부모에 쌓이면 안 된다");
            Message::assistant_text("끝")
        }),
    ];
    let (agent, mut session) = setup(dir.path(), steps);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let out = agent.run_turn(&mut session, "위임해줘".into(), &tx, &CancellationToken::new()).await.unwrap();
    assert_eq!(out, TurnOutcome::Completed);
    assert_eq!(std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(), "done\n");

    let report = last_tool_result(session.conversation.messages());
    assert!(report.contains("[상태: 완료 · 도구 호출 1회 · 토큰 입력 200 / 출력 20]"), "{report}");
    assert!(report.contains("notes.txt 에 done 을 썼습니다"));

    drop(tx);
    let mut events = Vec::new();
    while let Some(e) = rx.recv().await {
        events.push(e);
    }
    assert!(
        events.iter().any(
            |e| matches!(e, AgentEvent::SubagentProgress { task: 1, message } if message.starts_with("write_file"))
        )
    );
    // 하위 사용량 2회 + 부모 2회
    assert_eq!(events.iter().filter(|e| matches!(e, AgentEvent::Usage(_))).count(), 4);
}

#[tokio::test]
async fn tasks_run_concurrently_and_report_in_order() {
    let dir = tempfile::tempdir().unwrap();
    // 하위 둘이 동시에 기다려야만 풀리는 장벽: 순서대로 실행하면 교착된다.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    struct Gate {
        barrier: Arc<tokio::sync::Barrier>,
    }
    #[async_trait]
    impl kkotge_tools::Tool for Gate {
        fn spec(&self) -> kkotge_core::ToolSpec {
            kkotge_core::ToolSpec {
                name: "rendezvous".into(),
                description: "test".into(),
                parameters: json!({"type": "object"}),
            }
        }
        fn toolset(&self) -> &'static str {
            "files"
        }
        async fn call(&self, _: serde_json::Value, _: &ToolContext) -> kkotge_tools::ToolResult {
            tokio::time::timeout(std::time::Duration::from_secs(5), self.barrier.wait())
                .await
                .map_err(|_| kkotge_tools::ToolError("동시에 실행되지 않음".into()))?;
            Ok("met".into())
        }
    }

    let child_step = || -> Step {
        Box::new(|req| {
            let goal = req.messages[0].text();
            if req.messages.len() == 1 {
                call("g", "rendezvous", json!({}))
            } else {
                Message::assistant_text(format!("보고: {}", goal.trim()))
            }
        })
    };
    let steps: Vec<Step> = vec![
        Box::new(|_| call("p1", "delegate_task", json!({"tasks": [{"goal": "A"}, {"goal": "B"}]}))),
        child_step(),
        child_step(),
        child_step(),
        child_step(),
        Box::new(|_| Message::assistant_text("끝")),
    ];
    let provider: Arc<dyn Provider> = Arc::new(Scripted { steps: Mutex::new(steps.into()) });
    let (mut agent, mut session) = setup(dir.path(), vec![]);
    let mut child_tools = ToolRegistry::new(100_000);
    child_tools.register(Arc::new(Gate { barrier }));
    let mut tools = ToolRegistry::new(100_000);
    tools.register(Arc::new(DelegateTool {
        provider: provider.clone(),
        model: "m".into(),
        tools: Arc::new(child_tools),
        settings: settings(),
        cfg: Arc::new(Config::default()),
        home: Home::new(dir.path().join(".home")),
        max_concurrent: 3,
    }));
    agent.provider = provider;
    agent.tools = Arc::new(tools);

    let (tx, _rx) = mpsc::unbounded_channel();
    let out = agent.run_turn(&mut session, "둘 다".into(), &tx, &CancellationToken::new()).await.unwrap();
    assert_eq!(out, TurnOutcome::Completed);
    let report = last_tool_result(session.conversation.messages());
    let a = report.find("## 작업 1: A").expect(&report);
    let b = report.find("## 작업 2: B").expect(&report);
    assert!(a < b);
    assert!(report.contains("보고: A") && report.contains("보고: B"));
    assert_eq!(report.matches("상태: 완료").count(), 2, "{report}");
}

#[tokio::test]
async fn too_many_tasks_is_a_tool_error() {
    let dir = tempfile::tempdir().unwrap();
    let steps: Vec<Step> = vec![
        Box::new(|_| {
            call("p1", "delegate_task", json!({"tasks": [{"goal": "1"}, {"goal": "2"}, {"goal": "3"}, {"goal": "4"}]}))
        }),
        Box::new(|req| {
            let Message::Tool { content, is_error, .. } = req.messages.last().unwrap() else { panic!() };
            assert!(*is_error);
            assert!(content.contains("검증") || content.contains("1–3"), "{content}");
            Message::assistant_text("알겠습니다")
        }),
    ];
    let (agent, mut session) = setup(dir.path(), steps);
    let (tx, _rx) = mpsc::unbounded_channel();
    agent.run_turn(&mut session, "많이".into(), &tx, &CancellationToken::new()).await.unwrap();
}
