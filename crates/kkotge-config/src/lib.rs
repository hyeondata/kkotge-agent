//! 설정.
//!
//! - [`Home`] — 상태 디렉터리 (`$KKOTGE_HOME`, 기본 `~/.kkotge`) 와 그 안의 경로들
//! - [`Config`] — `config.toml` (모든 키에 기본값이 있어 파일이 없어도 동작)
//! - [`Secrets`] — 프로세스 환경변수 → `.env` 순으로 비밀값 조회
//! - [`ProviderConfig`] — 내장 프리셋 위에 사용자 설정을 덮어쓴 프로바이더 설정

mod home;
mod provider;
mod secrets;

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub use home::Home;
pub use provider::{ApiKind, ProviderConfig, ProviderPatch, ThinkingMode, builtin_providers};
pub use secrets::Secrets;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("설정 파일을 읽을 수 없습니다 ({path}): {source}")]
    Io { path: String, source: std::io::Error },
    #[error("config.toml 형식 오류: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("알 수 없는 프로바이더 `{0}` (내장: anthropic, openai, openrouter, ollama)")]
    UnknownProvider(String),
    #[error("프로바이더 `{0}` 에 base_url 과 api 가 필요합니다")]
    IncompleteProvider(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub model: ModelConfig,
    pub providers: BTreeMap<String, ProviderPatch>,
    pub agent: AgentConfig,
    pub tools: ToolsConfig,
    pub approvals: ApprovalsConfig,
    pub compression: CompressionConfig,
    pub context: ContextConfig,
    pub memory: MemoryConfig,
    pub web: WebConfig,
    pub mcp: McpConfig,
    pub delegation: DelegationConfig,
    pub skills: SkillsConfig,
    pub gateway: GatewayConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    pub provider: String,
    pub name: String,
    /// 응답 최대 토큰. 없으면 프로바이더 기본값.
    pub max_tokens: Option<u32>,
    /// 컨텍스트 창 크기. 없으면 모델 이름으로 추정.
    pub context_window: Option<u64>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self { provider: "anthropic".into(), name: "claude-opus-5-5".into(), max_tokens: None, context_window: None }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// 한 턴에서 허용하는 모델 호출 횟수.
    pub max_iterations: u32,
    /// 동시에 실행할 수 있는 읽기 전용 도구 수.
    pub max_parallel_tools: usize,
    /// 스트림이 이 시간 동안 아무것도 보내지 않으면 끊는다.
    pub stream_idle_timeout_secs: u64,
    /// 재시도 가능한 API 오류의 최대 재시도 횟수.
    pub max_retries: u32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self { max_iterations: 90, max_parallel_tools: 8, stream_idle_timeout_secs: 300, max_retries: 4 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// 켤 툴셋: files, terminal, todo, memory, session_search, web, docs, mcp, skills, delegate
    pub enabled: Vec<String>,
    pub terminal_timeout_secs: u64,
    /// 도구 결과 하나의 최대 문자 수. 넘으면 앞 40% / 뒤 60% 를 남기고 자른다.
    pub max_result_chars: usize,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            enabled: [
                "files",
                "terminal",
                "todo",
                "memory",
                "session_search",
                "web",
                "docs",
                "mcp",
                "skills",
                "delegate",
            ]
            .map(String::from)
            .to_vec(),
            terminal_timeout_secs: 180,
            max_result_chars: 100_000,
        }
    }
}

/// 메시징 게이트웨이 (`kkotge gateway`): 채팅 앱에서 에이전트와 대화.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayConfig {
    /// 승인 요청에 답을 기다리는 시간. 지나면 거부.
    pub approval_timeout_secs: u64,
    /// 도구 실행 상황을 한 메시지로 보여 주고 고쳐 가며 갱신할지.
    pub show_tool_progress: bool,
    /// 새 대화의 작업 디렉터리. 없으면 게이트웨이를 시작한 디렉터리.
    pub cwd: Option<std::path::PathBuf>,
    pub telegram: TelegramConfig,
    pub slack: SlackConfig,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            approval_timeout_secs: 600,
            show_tool_progress: true,
            cwd: None,
            telegram: TelegramConfig::default(),
            slack: SlackConfig::default(),
        }
    }
}

/// 사용자 ID 목록. 숫자(텔레그램)와 문자열(슬랙) 모두 받는다.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct UserIds(pub Vec<String>);

impl<'de> Deserialize<'de> for UserIds {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Id {
            Num(i64),
            Str(String),
        }
        let ids = Vec::<Id>::deserialize(d)?;
        Ok(UserIds(
            ids.into_iter()
                .map(|i| match i {
                    Id::Num(n) => n.to_string(),
                    Id::Str(s) => s.trim().to_string(),
                })
                .collect(),
        ))
    }
}

impl UserIds {
    pub fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|x| x == id)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// 텔레그램 봇. 토큰은 비밀값 `TELEGRAM_BOT_TOKEN`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramConfig {
    pub enabled: bool,
    /// 대화를 허용할 텔레그램 사용자 ID (숫자). 비어 있으면 아무도 쓸 수 없다.
    pub allowed_users: UserIds,
    /// 그룹에서는 봇을 멘션(@봇이름)하거나 봇 메시지에 답장할 때만 응답.
    pub require_mention_in_groups: bool,
    /// Bot API 주소 (자체 호스팅 Bot API 서버용).
    pub api_base: String,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_users: UserIds::default(),
            require_mention_in_groups: true,
            api_base: "https://api.telegram.org".into(),
        }
    }
}

/// 슬랙 앱 (Socket Mode). 토큰은 비밀값 `SLACK_BOT_TOKEN`(xoxb-), `SLACK_APP_TOKEN`(xapp-).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SlackConfig {
    pub enabled: bool,
    /// 대화를 허용할 슬랙 사용자 ID (U…). 비어 있으면 아무도 쓸 수 없다.
    pub allowed_users: UserIds,
    pub api_base: String,
}

impl Default for SlackConfig {
    fn default() -> Self {
        Self { enabled: false, allowed_users: UserIds::default(), api_base: "https://slack.com/api".into() }
    }
}

/// 서브에이전트 위임 (`delegate_task` 도구).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DelegationConfig {
    /// 한 번의 `delegate_task` 호출에서 동시에 돌릴 수 있는 하위 작업 수.
    pub max_concurrent: usize,
    /// 하위 에이전트 한 명의 모델 호출 한도.
    pub max_iterations: u32,
    /// 하위 에이전트가 쓸 툴셋. 없으면 부모의 툴셋에서 `memory`, `delegate` 를 뺀 것.
    pub toolsets: Option<Vec<String>>,
    /// 하위 에이전트용 프로바이더·모델. 없으면 부모와 같다.
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl Default for DelegationConfig {
    fn default() -> Self {
        Self { max_concurrent: 3, max_iterations: 50, toolsets: None, provider: None, model: None }
    }
}

/// 하위 에이전트가 절대 쓰지 않는 툴셋: 재귀 위임, 공유 장기 기억 쓰기.
pub const DELEGATION_BLOCKED_TOOLSETS: &[&str] = &["delegate", "memory"];

impl DelegationConfig {
    /// 부모 툴셋을 기준으로 하위 에이전트 툴셋을 정한다. 차단 목록은 설정과 무관하게 뺀다.
    pub fn child_toolsets(&self, parent: &[String]) -> Vec<String> {
        let base = self.toolsets.as_deref().unwrap_or(parent);
        base.iter()
            .filter(|t| parent.contains(t) && !DELEGATION_BLOCKED_TOOLSETS.contains(&t.as_str()))
            .cloned()
            .collect()
    }
}

/// 스킬: `SKILL.md` 가 든 디렉터리. 사용자 디렉터리 `~/.kkotge/skills` 는 항상 읽는다.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    /// 작업 디렉터리의 `.kkotge/skills/` 도 읽을지. 같은 이름이면 프로젝트 스킬이 이긴다.
    pub load_project: bool,
    /// 추가로 읽을 스킬 디렉터리 (읽기 전용, 사용자 디렉터리보다 우선순위가 낮다).
    pub extra_dirs: Vec<std::path::PathBuf>,
    /// 시스템 프롬프트의 스킬 목록에 넣을 설명 최대 글자 수.
    pub max_description_chars: usize,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self { load_project: true, extra_dirs: Vec::new(), max_description_chars: 200 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    /// 위험한 명령마다 사용자에게 묻는다.
    #[default]
    Manual,
    /// 묻지 않고 실행한다 (차단 규칙은 여전히 적용).
    Auto,
    /// 위험한 명령은 묻지 않고 거부한다 (무인 실행용).
    Deny,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApprovalsConfig {
    pub mode: ApprovalMode,
    /// 위험해 보여도 항상 허용할 명령 정규식.
    pub allow: Vec<String>,
    /// 모드와 무관하게 항상 차단할 명령 정규식.
    pub deny: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompressionConfig {
    pub enabled: bool,
    /// 추정 토큰이 컨텍스트 창의 이 비율을 넘으면 압축한다.
    pub threshold: f64,
    /// 압축할 때 그대로 남길 최근 메시지 수 (최소값).
    pub keep_recent_messages: usize,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self { enabled: true, threshold: 0.5, keep_recent_messages: 8 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextConfig {
    /// 작업 디렉터리의 프로젝트 지침 파일을 시스템 프롬프트에 넣을지.
    pub load_project_files: bool,
    pub project_files: Vec<String>,
    pub max_file_chars: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            load_project_files: true,
            project_files: ["AGENTS.md", "CLAUDE.md", ".kkotge.md"].map(String::from).to_vec(),
            max_file_chars: 20_000,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub enabled: bool,
    pub memory_char_limit: usize,
    pub user_char_limit: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self { enabled: true, memory_char_limit: 2_200, user_char_limit: 1_375 }
    }
}

/// 검색 백엔드.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchBackend {
    /// 설정된 것 중 첫 번째: Tavily 키 → Brave 키 → SearXNG 주소 → 내장 메타검색.
    #[default]
    Auto,
    Tavily,
    Brave,
    Searxng,
    /// 키 없는 내장 메타검색 (DuckDuckGo · Bing · Wikipedia 에 동시에 묻고 결과를 합친다).
    Builtin,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
    pub search_backend: SearchBackend,
    /// SearXNG 인스턴스 주소 (예: `http://localhost:8888`). JSON 출력이 켜져 있어야 한다.
    pub searxng_url: Option<String>,
    pub search_results: usize,
    pub fetch_timeout_secs: u64,
    /// 내려받을 최대 바이트.
    pub fetch_max_bytes: usize,
    /// web_fetch 가 한 번에 돌려줄 최대 문자 수 (나머지는 offset 으로 이어 읽기).
    pub fetch_max_chars: usize,
    /// 내장 메타검색이 쓸 엔진: duckduckgo, bing, wikipedia. 비우면 내장 메타검색을 끈다.
    pub builtin_engines: Vec<String>,
    /// 내장 메타검색에서 엔진 하나를 기다리는 시간.
    pub builtin_engine_timeout_secs: u64,
    /// 검색 API 가 실패하면 내장 메타검색으로 다시 시도.
    pub builtin_fallback: bool,
    /// localhost·사설망 주소 접근 허용 (기본 false: SSRF 방지). 클라우드 메타데이터 주소는 이 값과 무관하게 항상 막는다.
    pub allow_private_hosts: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            search_backend: SearchBackend::Auto,
            searxng_url: None,
            search_results: 5,
            fetch_timeout_secs: 30,
            fetch_max_bytes: 5_000_000,
            fetch_max_chars: 40_000,
            builtin_engines: ["duckduckgo", "bing", "wikipedia"].map(String::from).to_vec(),
            builtin_engine_timeout_secs: 10,
            builtin_fallback: true,
            allow_private_hosts: false,
        }
    }
}

/// MCP 서버 연결 (`[mcp]`, `[mcp.servers.<이름>]`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// 서버 하나가 연결·초기화·도구 목록까지 끝내야 하는 시간.
    pub startup_timeout_secs: u64,
    /// 도구 호출 하나의 기본 시간 제한.
    pub call_timeout_secs: u64,
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self { startup_timeout_secs: 30, call_timeout_secs: 120, servers: BTreeMap::new() }
    }
}

/// MCP 도구 호출 전 승인.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpApproval {
    /// 서버가 파괴적(`destructiveHint: true`)이라고 표시한 도구만 묻는다.
    #[default]
    Destructive,
    /// 읽기 전용(`readOnlyHint: true`)이 아닌 도구는 모두 묻는다.
    Ask,
    /// 묻지 않는다.
    Auto,
}

/// MCP 서버 하나. `command`(stdio 자식 프로세스) 또는 `url`(Streamable HTTP) 중 하나.
/// `env`, `headers`, `args` 의 값에 `${이름}` 을 쓰면 환경변수·`.env` 값으로 바꾼다.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerConfig {
    pub enabled: bool,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// 비어 있지 않으면 이 도구들만 쓴다.
    pub include_tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    pub approval: McpApproval,
    /// 이 서버의 도구 호출 시간 제한 (없으면 `[mcp] call_timeout_secs`).
    pub timeout_secs: Option<u64>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            include_tools: Vec::new(),
            exclude_tools: Vec::new(),
            approval: McpApproval::Destructive,
            timeout_secs: None,
        }
    }
}

impl Config {
    /// 홈의 `config.toml` 을 읽는다. 파일이 없으면 기본값.
    pub fn load(home: &Home) -> Result<Self, ConfigError> {
        Self::load_path(&home.config_path())
    }

    pub fn load_path(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Io { path: path.display().to_string(), source }),
        }
    }

    /// 이름으로 프로바이더 설정을 만든다: 내장 프리셋 + 사용자 패치.
    pub fn provider(&self, name: &str) -> Result<ProviderConfig, ConfigError> {
        let preset = builtin_providers().remove(name);
        let patch = self.providers.get(name);
        match (preset, patch) {
            (Some(base), Some(p)) => Ok(p.apply(base)),
            (Some(base), None) => Ok(base),
            (None, Some(p)) => p.build(name).ok_or_else(|| ConfigError::IncompleteProvider(name.into())),
            (None, None) => Err(ConfigError::UnknownProvider(name.into())),
        }
    }

    /// 컨텍스트 창 크기: 설정값 → 프로바이더 설정 → 모델 이름 추정.
    pub fn context_window(&self, provider: &ProviderConfig) -> u64 {
        self.model.context_window.or(provider.context_window).unwrap_or_else(|| guess_context_window(&self.model.name))
    }

    /// `kkotge config init` 이 쓰는 주석 달린 기본 설정 파일.
    pub fn template() -> &'static str {
        include_str!("template.toml")
    }
}

/// 모델 이름으로 컨텍스트 창을 추정한다. 모르면 128K.
pub fn guess_context_window(model: &str) -> u64 {
    let m = model.to_ascii_lowercase();
    if m.contains("claude-haiku-4-5") {
        200_000
    } else if m.starts_with("claude-") || m.contains("/claude-") || m.contains("gpt-4.1") || m.contains("gemini") {
        1_000_000
    } else if m.contains("gpt-5") {
        400_000
    } else {
        128_000
    }
}

#[cfg(test)]
mod gateway_tests {
    use super::*;

    #[test]
    fn user_ids_accept_numbers_and_strings() {
        let cfg: Config = toml::from_str(
            "[gateway.telegram]\nenabled = true\nallowed_users = [123456789, \"42\"]\n[gateway.slack]\nallowed_users = [\"U01ABC\"]",
        )
        .unwrap();
        assert!(cfg.gateway.telegram.allowed_users.contains("123456789"));
        assert!(cfg.gateway.telegram.allowed_users.contains("42"));
        assert!(cfg.gateway.slack.allowed_users.contains("U01ABC"));
        assert!(!cfg.gateway.slack.enabled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load_path(&dir.path().join("missing.toml")).unwrap();
        assert_eq!(cfg.model.provider, "anthropic");
        assert_eq!(cfg.model.name, "claude-opus-5-5");
    }

    #[test]
    fn template_parses_to_defaults() {
        let cfg: Config = toml::from_str(Config::template()).unwrap();
        assert_eq!(cfg.model.name, Config::default().model.name);
        assert_eq!(cfg.tools.enabled, Config::default().tools.enabled);
    }

    #[test]
    fn patch_overrides_only_given_fields() {
        let cfg: Config = toml::from_str(
            r#"
            [providers.anthropic]
            effort = "xhigh"
            "#,
        )
        .unwrap();
        let p = cfg.provider("anthropic").unwrap();
        assert_eq!(p.effort.as_deref(), Some("xhigh"));
        assert_eq!(p.base_url, "https://api.anthropic.com");
    }

    #[test]
    fn custom_provider_requires_base_url_and_api() {
        let cfg: Config = toml::from_str(
            r#"
            [providers.local]
            base_url = "http://localhost:8000/v1"
            api = "chat_completions"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.provider("local").unwrap().api, ApiKind::ChatCompletions);
        let bad: Config = toml::from_str("[providers.x]\nbase_url = \"http://x\"").unwrap();
        assert!(matches!(bad.provider("x"), Err(ConfigError::IncompleteProvider(_))));
        assert!(matches!(bad.provider("nope"), Err(ConfigError::UnknownProvider(_))));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("[model]\nnmae = \"x\"").is_err());
    }
}
