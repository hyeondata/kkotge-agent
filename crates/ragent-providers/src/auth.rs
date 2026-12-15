//! API 키 / 토큰 해석.

use std::time::{Duration, Instant};

use ragent_config::{ApiKind, ProviderConfig, Secrets};
use tokio::sync::Mutex;

use crate::ProviderError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credential {
    /// 프로바이더 고유 API 키 (Anthropic 은 `x-api-key`, OpenAI 호환은 Bearer).
    ApiKey(String),
    /// `Authorization: Bearer` 로 보내는 토큰.
    Bearer(String),
    /// 인증 없음 (로컬 서버).
    None,
}

const CMD_TOKEN_TTL: Duration = Duration::from_secs(300);

pub struct AuthSource {
    provider: String,
    api: ApiKind,
    key_env: Option<String>,
    cmd: Option<String>,
    secrets: Secrets,
    cached: Mutex<Option<(String, Instant)>>,
}

impl AuthSource {
    pub fn new(cfg: &ProviderConfig, secrets: Secrets) -> Self {
        Self {
            provider: cfg.name.clone(),
            api: cfg.api,
            key_env: cfg.api_key_env.clone(),
            cmd: cfg.api_key_cmd.clone(),
            secrets,
            cached: Mutex::new(None),
        }
    }

    /// 순서: 설정된 키 환경변수 → (Anthropic) `ANTHROPIC_AUTH_TOKEN` → `api_key_cmd`.
    pub async fn resolve(&self) -> Result<Credential, ProviderError> {
        if let Some(key) = self.key_env.as_deref().and_then(|k| self.secrets.get(k)) {
            return Ok(Credential::ApiKey(key));
        }
        if self.api == ApiKind::AnthropicMessages
            && let Some(tok) = self.secrets.get("ANTHROPIC_AUTH_TOKEN")
        {
            return Ok(Credential::Bearer(tok));
        }
        if let Some(cmd) = &self.cmd {
            return self.from_command(cmd).await.map(Credential::Bearer);
        }
        match &self.key_env {
            None => Ok(Credential::None),
            Some(env) => Err(ProviderError::Auth(format!(
                "`{env}` 가 설정되지 않았습니다. 환경변수나 ~/.ragent/.env 에 넣거나, \
                 [providers.{}] api_key_cmd 를 설정하세요",
                self.provider
            ))),
        }
    }

    async fn from_command(&self, cmd: &str) -> Result<String, ProviderError> {
        let mut cached = self.cached.lock().await;
        if let Some((tok, at)) = cached.as_ref()
            && at.elapsed() < CMD_TOKEN_TTL
        {
            return Ok(tok.clone());
        }
        let out = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new("sh").arg("-c").arg(cmd).output(),
        )
        .await
        .map_err(|_| ProviderError::Auth(format!("`{cmd}` 가 30초 안에 끝나지 않았습니다")))?
        .map_err(|e| ProviderError::Auth(format!("`{cmd}` 실행 실패: {e}")))?;
        if !out.status.success() {
            return Err(ProviderError::Auth(format!(
                "`{cmd}` 가 실패했습니다: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if tok.is_empty() {
            return Err(ProviderError::Auth(format!("`{cmd}` 가 빈 토큰을 출력했습니다")));
        }
        *cached = Some((tok.clone(), Instant::now()));
        Ok(tok)
    }
}
