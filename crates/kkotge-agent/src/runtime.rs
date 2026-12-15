//! 설정, 비밀값, 저장소, 승인자를 묶어 에이전트와 세션을 만든다.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kkotge_config::{Config, Home, ProviderConfig, Secrets};
use kkotge_core::Conversation;
use kkotge_store::{NewSession, Store};
use kkotge_tools::{ApprovalGate, Approver, ToolContext, ToolRegistry, ToolSettings};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, AgentError, AgentSettings, Session};
use crate::delegate;
use crate::prompt;

pub struct Runtime {
    pub cfg: Config,
    pub home: Home,
    pub secrets: Secrets,
    pub store: Option<Store>,
    pub approver: Arc<dyn Approver>,
    /// 연결된 MCP 서버들 ([`kkotge_mcp::McpHub::connect`]). 없으면 `Arc::default()`.
    pub mcp: Arc<kkotge_mcp::McpHub>,
}

impl Runtime {
    pub fn provider_config(&self, name: &str) -> Result<ProviderConfig, AgentError> {
        self.cfg.provider(name).map_err(|e| AgentError::Other(e.to_string()))
    }

    /// 프로바이더와 모델로 에이전트를 만든다.
    pub fn agent(&self, provider_name: &str, model: &str) -> Result<Agent, AgentError> {
        let (provider, settings) = self.model_parts(provider_name, model, self.cfg.agent.max_iterations)?;
        let mut tools = self.registry();
        if self.cfg.tools.enabled.iter().any(|t| t == "delegate") {
            let d = &self.cfg.delegation;
            let child_sets = d.child_toolsets(&self.cfg.tools.enabled);
            let child_tools =
                tools.subset(|t| child_sets.iter().any(|s| s == t.toolset()) && t.spec().name != delegate::TOOL_NAME);
            let (child_provider, child_settings, child_model) = match (&d.provider, &d.model) {
                (None, None) => {
                    (provider.clone(), AgentSettings { max_iterations: d.max_iterations, ..settings.clone() }, model)
                }
                (p, m) => {
                    let p = p.as_deref().unwrap_or(provider_name);
                    let m = m.as_deref().unwrap_or(model);
                    let (cp, cs) = self.model_parts(p, m, d.max_iterations)?;
                    (cp, cs, m)
                }
            };
            tools.register(Arc::new(delegate::DelegateTool {
                provider: child_provider,
                model: child_model.to_string(),
                tools: Arc::new(child_tools),
                settings: child_settings,
                cfg: Arc::new(self.cfg.clone()),
                home: self.home.clone(),
                max_concurrent: d.max_concurrent.max(1),
            }));
        }
        Ok(Agent { provider, model: model.to_string(), tools: Arc::new(tools), settings, store: self.store.clone() })
    }

    fn model_parts(
        &self,
        provider_name: &str,
        model: &str,
        max_iterations: u32,
    ) -> Result<(Arc<dyn kkotge_providers::Provider>, AgentSettings), AgentError> {
        let mut pcfg = self.provider_config(provider_name)?;
        if pcfg.api == kkotge_config::ApiKind::CodexResponses && pcfg.oauth_file.is_none() {
            pcfg.oauth_file = Some(self.home.codex_auth_path());
        }
        let mut cfg = self.cfg.clone();
        cfg.model.name = model.to_string();
        let context_window = cfg.context_window(&pcfg);
        let provider = kkotge_providers::build_provider(
            pcfg,
            self.secrets.clone(),
            Duration::from_secs(self.cfg.agent.stream_idle_timeout_secs),
        )?;
        let settings = AgentSettings {
            max_iterations,
            max_parallel_tools: self.cfg.agent.max_parallel_tools,
            max_retries: self.cfg.agent.max_retries,
            max_tokens: self.cfg.model.max_tokens,
            context_window,
            compression: self.cfg.compression.clone(),
        };
        Ok((provider, settings))
    }

    /// 내장 도구 + (툴셋 `mcp` 가 켜져 있으면) MCP 도구. 이름이 겹치면 내장 도구가 이긴다.
    pub fn registry(&self) -> ToolRegistry {
        let mut reg = ToolRegistry::builtin(&self.cfg.tools.enabled, self.cfg.tools.max_result_chars);
        if self.cfg.tools.enabled.iter().any(|t| t == "mcp") {
            for tool in self.mcp.tools() {
                if !reg.register(tool.clone()) {
                    tracing::warn!(tool = %tool.spec().name, "MCP 도구 이름이 겹쳐 건너뜀");
                }
            }
        }
        reg
    }

    fn tool_context(&self, session_id: &str, cwd: PathBuf) -> Result<ToolContext, AgentError> {
        let gate = ApprovalGate::new(&self.cfg.approvals, self.approver.clone())
            .map_err(|e| AgentError::Other(format!("approvals 정규식 오류: {e}")))?;
        Ok(ToolContext {
            session_id: session_id.to_string(),
            home: self.home.clone(),
            cwd: Arc::new(Mutex::new(cwd)),
            gate: Arc::new(gate),
            todos: Arc::default(),
            store: self.store.clone(),
            settings: Arc::new(ToolSettings {
                terminal_timeout_secs: self.cfg.tools.terminal_timeout_secs,
                memory_char_limit: self.cfg.memory.memory_char_limit,
                user_char_limit: self.cfg.memory.user_char_limit,
                skills: self.cfg.skills.clone(),
            }),
            web: Arc::new(kkotge_tools::web::WebEnv::new(self.cfg.web.clone(), self.secrets.clone())),
            cancel: CancellationToken::new(),
            events: None,
        })
    }

    /// 새 세션: 시스템 프롬프트를 만들어 고정하고 저장소에 기록한다.
    pub async fn new_session(&self, agent: &Agent, cwd: PathBuf) -> Result<Session, AgentError> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let inputs = prompt::gather(&self.home, &self.cfg, &cwd);
        let system = prompt::build_system_prompt(&inputs);
        if let Some(store) = self.store.clone() {
            let (id2, provider, model, cwd_s, sys) = (
                id.clone(),
                agent.provider.name().to_string(),
                agent.model.clone(),
                cwd.display().to_string(),
                system.clone(),
            );
            tokio::task::spawn_blocking(move || {
                store.create_session(&NewSession {
                    id: &id2,
                    provider: &provider,
                    model: &model,
                    cwd: &cwd_s,
                    system_prompt: &sys,
                })
            })
            .await
            .map_err(|e| AgentError::Other(e.to_string()))??;
        }
        let tools = self.tool_context(&id, cwd)?;
        Ok(Session::new(id, Conversation::new(system), tools, 0, false))
    }

    /// 저장된 세션을 이어간다. 시스템 프롬프트는 저장된 것을 그대로 쓴다 (캐시 접두 유지).
    pub async fn resume_session(&self, id_or_prefix: &str) -> Result<Session, AgentError> {
        let store = self.store.clone().ok_or_else(|| AgentError::Other("세션 저장소가 없습니다".into()))?;
        let prefix = id_or_prefix.to_string();
        let stored = tokio::task::spawn_blocking(move || {
            let id = store.resolve_id(&prefix)?;
            store.load(&id)
        })
        .await
        .map_err(|e| AgentError::Other(e.to_string()))??;
        let count = stored.messages.len();
        let conversation =
            Conversation::from_parts(stored.system_prompt, stored.messages, stored.meta.history_rewritten)?;
        let cwd = PathBuf::from(&stored.meta.cwd);
        let cwd = if cwd.is_dir() { cwd } else { std::env::current_dir().unwrap_or_default() };
        let tools = self.tool_context(&stored.meta.id, cwd)?;
        let mut session = Session::new(stored.meta.id, conversation, tools, count, stored.meta.title.is_some());
        session.usage = stored.meta.usage;
        Ok(session)
    }
}
