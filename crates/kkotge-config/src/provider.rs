use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 프로바이더 와이어 프로토콜.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiKind {
    /// Anthropic Messages API (`POST /v1/messages`).
    AnthropicMessages,
    /// OpenAI 호환 Chat Completions (`POST /chat/completions`). OpenAI, OpenRouter, Ollama, vLLM 등.
    ChatCompletions,
    /// ChatGPT 구독(Codex 백엔드) Responses API (`POST /responses`). 인증은 `kkotge login codex`.
    CodexResponses,
}

impl ApiKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ApiKind::AnthropicMessages => "anthropic_messages",
            ApiKind::ChatCompletions => "chat_completions",
            ApiKind::CodexResponses => "codex_responses",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingMode {
    /// 모델이 사고 깊이를 스스로 정한다 (Anthropic `thinking: {type: "adaptive"}`).
    #[default]
    Adaptive,
    /// `thinking` 필드를 보내지 않는다. 사고를 지원하지 않는 모델용.
    Omit,
}

/// 해석이 끝난 프로바이더 설정.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderConfig {
    pub name: String,
    pub api: ApiKind,
    pub base_url: String,
    /// API 키를 읽을 환경변수 / `.env` 키.
    pub api_key_env: Option<String>,
    /// 키가 없을 때 토큰을 얻는 명령 (예: `ant auth print-credentials --access-token`).
    /// 출력은 `Authorization: Bearer` 로 보낸다.
    pub api_key_cmd: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub default_max_tokens: Option<u32>,
    pub context_window: Option<u64>,
    /// Chat Completions 에서 최대 토큰 필드 이름 (`max_tokens` 또는 `max_completion_tokens`).
    pub max_tokens_field: String,
    /// Anthropic `output_config.effort` (low/medium/high/xhigh/max).
    pub effort: Option<String>,
    pub thinking: ThinkingMode,
    /// Anthropic `thinking.display` (summarized/omitted).
    pub thinking_display: Option<String>,
    /// Anthropic 서버 측 거절 폴백 (`"default"` 또는 None).
    pub server_fallbacks: Option<String>,
    /// 프롬프트 캐시 TTL (`5m` 또는 `1h`).
    pub cache_ttl: Option<String>,
    /// OAuth 토큰 파일 (Codex). 설정 파일이 아니라 런타임이 홈 디렉터리 기준으로 채운다.
    pub oauth_file: Option<std::path::PathBuf>,
}

/// `config.toml` 의 `[providers.<name>]`. 모든 필드가 선택이며 프리셋 위에 덮어쓴다.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderPatch {
    pub api: Option<ApiKind>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_cmd: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub default_max_tokens: Option<u32>,
    pub context_window: Option<u64>,
    pub max_tokens_field: Option<String>,
    pub effort: Option<String>,
    pub thinking: Option<ThinkingMode>,
    pub thinking_display: Option<String>,
    /// 빈 문자열이면 끈다.
    pub server_fallbacks: Option<String>,
    pub cache_ttl: Option<String>,
}

fn non_empty(v: String) -> Option<String> {
    (!v.is_empty()).then_some(v)
}

impl ProviderPatch {
    pub fn apply(&self, mut base: ProviderConfig) -> ProviderConfig {
        if let Some(v) = self.api {
            base.api = v;
        }
        if let Some(v) = &self.base_url {
            base.base_url = v.clone();
        }
        if let Some(v) = &self.api_key_env {
            base.api_key_env = non_empty(v.clone());
        }
        if let Some(v) = &self.api_key_cmd {
            base.api_key_cmd = non_empty(v.clone());
        }
        if let Some(v) = &self.headers {
            base.headers.extend(v.clone());
        }
        if let Some(v) = self.default_max_tokens {
            base.default_max_tokens = Some(v);
        }
        if let Some(v) = self.context_window {
            base.context_window = Some(v);
        }
        if let Some(v) = &self.max_tokens_field {
            base.max_tokens_field = v.clone();
        }
        if let Some(v) = &self.effort {
            base.effort = non_empty(v.clone());
        }
        if let Some(v) = self.thinking {
            base.thinking = v;
        }
        if let Some(v) = &self.thinking_display {
            base.thinking_display = non_empty(v.clone());
        }
        if let Some(v) = &self.server_fallbacks {
            base.server_fallbacks = non_empty(v.clone());
        }
        if let Some(v) = &self.cache_ttl {
            base.cache_ttl = non_empty(v.clone());
        }
        base
    }

    /// 프리셋이 없는 사용자 정의 프로바이더. `api` 와 `base_url` 이 있어야 한다.
    pub fn build(&self, name: &str) -> Option<ProviderConfig> {
        let api = self.api?;
        let base_url = self.base_url.clone()?;
        let base = match api {
            ApiKind::AnthropicMessages => anthropic_preset(),
            ApiKind::ChatCompletions => chat_preset(name, &base_url, None),
            ApiKind::CodexResponses => codex_preset(),
        };
        let mut cfg = self.apply(base);
        cfg.name = name.to_string();
        Some(cfg)
    }
}

fn anthropic_preset() -> ProviderConfig {
    ProviderConfig {
        name: "anthropic".into(),
        api: ApiKind::AnthropicMessages,
        base_url: "https://api.anthropic.com".into(),
        api_key_env: Some("ANTHROPIC_API_KEY".into()),
        api_key_cmd: None,
        headers: BTreeMap::new(),
        default_max_tokens: Some(64_000),
        context_window: None,
        max_tokens_field: "max_tokens".into(),
        effort: Some("high".into()),
        thinking: ThinkingMode::Adaptive,
        thinking_display: Some("summarized".into()),
        server_fallbacks: Some("default".into()),
        cache_ttl: None,
        oauth_file: None,
    }
}

/// ChatGPT 구독 (Codex 백엔드). API 키 대신 `kkotge login codex` 로 받은 토큰을 쓴다.
fn codex_preset() -> ProviderConfig {
    ProviderConfig {
        name: "codex".into(),
        api: ApiKind::CodexResponses,
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        api_key_env: None,
        api_key_cmd: None,
        headers: BTreeMap::new(),
        default_max_tokens: None,
        context_window: None,
        max_tokens_field: "max_output_tokens".into(),
        effort: Some("medium".into()),
        thinking: ThinkingMode::Adaptive,
        thinking_display: None,
        server_fallbacks: None,
        cache_ttl: None,
        oauth_file: None,
    }
}

fn chat_preset(name: &str, base_url: &str, key_env: Option<&str>) -> ProviderConfig {
    ProviderConfig {
        name: name.into(),
        api: ApiKind::ChatCompletions,
        base_url: base_url.into(),
        api_key_env: key_env.map(String::from),
        api_key_cmd: None,
        headers: BTreeMap::new(),
        default_max_tokens: None,
        context_window: None,
        max_tokens_field: "max_tokens".into(),
        effort: None,
        thinking: ThinkingMode::Omit,
        thinking_display: None,
        server_fallbacks: None,
        cache_ttl: None,
        oauth_file: None,
    }
}

/// 내장 프로바이더 프리셋.
pub fn builtin_providers() -> BTreeMap<String, ProviderConfig> {
    let mut openai = chat_preset("openai", "https://api.openai.com/v1", Some("OPENAI_API_KEY"));
    openai.max_tokens_field = "max_completion_tokens".into();
    [
        anthropic_preset(),
        openai,
        chat_preset("openrouter", "https://openrouter.ai/api/v1", Some("OPENROUTER_API_KEY")),
        chat_preset("ollama", "http://localhost:11434/v1", None),
        codex_preset(),
    ]
    .into_iter()
    .map(|p| (p.name.clone(), p))
    .collect()
}
