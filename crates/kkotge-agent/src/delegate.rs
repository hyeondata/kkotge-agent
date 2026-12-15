//! 서브에이전트 위임: `delegate_task` 도구.
//!
//! 하위 에이전트는 빈 대화로 시작해 목표와 맥락만 받고, 자기 도구로 일한 뒤 최종 보고만 돌려준다.
//! 부모의 컨텍스트에는 중간 과정이 쌓이지 않는다. 여러 작업을 주면 동시에 돌린다.
//!
//! - 깊이는 1: 하위 에이전트의 도구에는 `delegate_task` 가 없다 (`DELEGATION_BLOCKED_TOOLSETS`).
//! - 공유: 승인 게이트(세션 허용 포함), 프로바이더, 작업 디렉터리의 시작값. 따로: 대화, todo, 작업 디렉터리 변경.
//! - 하위 대화는 저장하지 않는다. 사용량은 부모 화면의 합계에 더한다.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::join_all;
use kkotge_config::{Config, Home};
use kkotge_core::{AgentEvent, Conversation, Message, ToolSpec, Usage};
use kkotge_providers::Provider;
use kkotge_tools::{Tool, ToolContext, ToolError, ToolRegistry, ToolResult, truncate_chars};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::agent::{Agent, AgentSettings, Session, TurnOutcome};
use crate::prompt;

pub const TOOL_NAME: &str = "delegate_task";

pub struct DelegateTool {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    /// 하위 에이전트가 쓸 도구 (위임·장기 기억 제외).
    pub tools: Arc<ToolRegistry>,
    pub settings: AgentSettings,
    pub cfg: Arc<Config>,
    pub home: Home,
    pub max_concurrent: usize,
}

#[derive(Deserialize)]
struct Task {
    goal: String,
    #[serde(default)]
    context: Option<String>,
}

#[derive(Deserialize)]
struct Args {
    tasks: Vec<Task>,
}

struct Report {
    goal: String,
    status: String,
    text: String,
    tool_calls: usize,
    usage: Usage,
    ok: bool,
}

impl DelegateTool {
    async fn run_child(&self, index: usize, task: Task, cx: &ToolContext, cwd: PathBuf) -> Report {
        let mut inputs = prompt::gather(&self.home, &self.cfg, &cwd);
        // 스킬 목록은 하위 에이전트 도구에 skill_view 가 있을 때만 의미가 있다.
        if self.tools.get("skill_view").is_none() {
            inputs.skills = None;
        }
        let system = prompt::build_subagent_prompt(&inputs);
        let child_cx = ToolContext {
            session_id: format!("{}-sub{}", cx.session_id, index + 1),
            cwd: Arc::new(Mutex::new(cwd)),
            todos: Arc::default(),
            events: None,
            ..cx.clone()
        };
        let mut session = Session::new(child_cx.session_id.clone(), Conversation::new(system), child_cx, 0, true);
        let agent = Agent {
            provider: self.provider.clone(),
            model: self.model.clone(),
            tools: self.tools.clone(),
            settings: self.settings.clone(),
            store: None,
        };

        // 하위 이벤트 중 도구 진행·알림·사용량만 부모 화면으로 보낸다 (본문 스트림은 보내지 않음).
        let (tx, mut rx) = mpsc::unbounded_channel();
        let parent = cx.events.clone();
        let tag = index + 1;
        let forward = tokio::spawn(async move {
            let mut usage = Usage::default();
            while let Some(ev) = rx.recv().await {
                let progress = match ev {
                    AgentEvent::ToolStart { name, summary, .. } => Some(format!("{name} {summary}")),
                    AgentEvent::ToolEnd { ok: false, name, preview, .. } => Some(format!("{name} 실패: {preview}")),
                    AgentEvent::Notice(n) => Some(n),
                    AgentEvent::Retry { attempt, wait_secs, .. } => {
                        Some(format!("재시도 {attempt}회째 ({wait_secs}초 뒤)"))
                    }
                    AgentEvent::Usage(u) => {
                        usage += u;
                        if let Some(p) = &parent {
                            let _ = p.send(AgentEvent::Usage(u));
                        }
                        None
                    }
                    _ => None,
                };
                if let (Some(p), Some(message)) = (&parent, progress) {
                    let _ = p.send(AgentEvent::SubagentProgress { task: tag, message });
                }
            }
            usage
        });

        let input = match task.context.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            Some(c) => format!("{}\n\n<context>\n{c}\n</context>", task.goal),
            None => task.goal.clone(),
        };
        let result = agent.run_turn(&mut session, input, &tx, &cx.cancel).await;
        drop(tx);
        let usage = forward.await.unwrap_or_default();

        let messages = session.conversation.messages();
        let tool_calls = messages.iter().filter(|m| matches!(m, Message::Tool { .. })).count();
        let last_text = messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::Assistant { .. } if !m.text().trim().is_empty() => Some(m.text().trim().to_string()),
                _ => None,
            })
            .unwrap_or_default();
        let (status, ok) = match &result {
            Ok(TurnOutcome::Completed) => ("완료".to_string(), true),
            Ok(TurnOutcome::Interrupted) => ("중단됨".to_string(), false),
            Ok(TurnOutcome::BudgetExhausted) => {
                (format!("모델 호출 한도({}회)에 닿아 멈춤", self.settings.max_iterations), false)
            }
            Ok(TurnOutcome::Refused) => ("모델이 거절함".to_string(), false),
            Err(e) => (format!("오류: {e}"), false),
        };
        let text = if last_text.is_empty() { "(보고 없음)".to_string() } else { last_text };
        Report { goal: task.goal, status, text, tool_calls, usage, ok }
    }
}

#[async_trait]
impl Tool for DelegateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TOOL_NAME.into(),
            description: format!(
                "하위 에이전트에게 작업을 맡긴다. 하위 에이전트는 빈 대화에서 시작해 goal 과 context 만 보고, 자기 도구로 일한 뒤 \
                 최종 보고만 돌려준다 (중간 과정은 이 대화에 쌓이지 않음). 넓은 조사, 서로 독립인 여러 갈래, 결과만 필요한 긴 작업에 쓴다. \
                 tasks 를 여러 개(최대 {}) 주면 동시에 실행한다. 하위 에이전트는 이 대화를 모르므로 필요한 파일 경로·제약·완료 기준을 \
                 context 에 구체적으로 적는다. 같은 파일을 동시에 고치는 작업은 나누지 않는다. 하위 에이전트는 다시 위임하거나 장기 기억을 \
                 쓰지 못한다.",
                self.max_concurrent
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": self.max_concurrent,
                        "items": {
                            "type": "object",
                            "properties": {
                                "goal": {"type": "string", "description": "할 일과 완료 기준"},
                                "context": {"type": "string", "description": "필요한 배경: 관련 파일, 이미 알아낸 것, 제약"}
                            },
                            "required": ["goal"]
                        }
                    }
                },
                "required": ["tasks"]
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "delegate"
    }
    fn summarize(&self, args: &Value) -> String {
        let goals: Vec<String> = args
            .get("tasks")
            .and_then(Value::as_array)
            .map(|ts| {
                ts.iter()
                    .filter_map(|t| t.get("goal").and_then(Value::as_str))
                    .map(|g| truncate_chars(g.lines().next().unwrap_or(""), 50))
                    .collect()
            })
            .unwrap_or_default();
        match goals.len() {
            0 => String::new(),
            1 => goals[0].clone(),
            n => format!("{n}개 작업: {}", goals.join(" | ")),
        }
    }
    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: Args = serde_json::from_value(args)?;
        if a.tasks.is_empty() || a.tasks.len() > self.max_concurrent {
            return Err(ToolError(format!("tasks 는 1–{}개여야 합니다", self.max_concurrent)));
        }
        if let Some(t) = a.tasks.iter().find(|t| t.goal.trim().is_empty()) {
            return Err(ToolError(format!("goal 이 비어 있습니다: {:?}", t.context)));
        }
        let cwd = cx.cwd();
        let many = a.tasks.len() > 1;
        let reports =
            join_all(a.tasks.into_iter().enumerate().map(|(i, t)| self.run_child(i, t, cx, cwd.clone()))).await;

        if reports.iter().all(|r| !r.ok) && reports.iter().all(|r| r.status.starts_with("오류")) {
            return Err(ToolError(reports.iter().map(|r| r.status.clone()).collect::<Vec<_>>().join("\n")));
        }
        let mut out = String::new();
        for (i, r) in reports.iter().enumerate() {
            if many {
                out.push_str(&format!(
                    "## 작업 {}: {}\n",
                    i + 1,
                    truncate_chars(r.goal.lines().next().unwrap_or(""), 80)
                ));
            }
            out.push_str(&format!(
                "[상태: {} · 도구 호출 {}회 · 토큰 입력 {} / 출력 {}]\n\n{}\n",
                r.status,
                r.tool_calls,
                r.usage.total_input(),
                r.usage.output_tokens,
                r.text
            ));
            if many && i + 1 < reports.len() {
                out.push('\n');
            }
        }
        Ok(out.trim_end().to_string())
    }
}
