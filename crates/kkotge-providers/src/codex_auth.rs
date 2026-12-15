//! ChatGPT 계정(Codex) 로그인: device code 로그인, 토큰 저장, 자동 갱신.
//!
//! OpenAI 의 Codex CLI 와 같은 OAuth 흐름이다 (`auth.openai.com`). 토큰은 kkotge 전용 파일
//! (`~/.kkotge/auth/codex.json`, 권한 0600)에 두고 Codex CLI 의 `~/.codex/auth.json` 은 읽지도 쓰지도 않는다.
//! refresh token 은 한 번 쓰면 바뀌므로(rotation) 두 프로그램이 같은 토큰을 나눠 쓰면 서로의 로그인을 끊는다.
//!
//! **주의:** OpenAI 가 외부 도구의 ChatGPT 로그인 사용을 공식 허용한다는 문서는 없다 (ADR 0015).
//! 그래서 요청에는 kkotge 이름을 그대로 밝히고(`originator: kkotge-agent`), 로그인 전에 사용자 동의를 받는다.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::ProviderError;

pub const ISSUER: &str = "https://auth.openai.com";
/// Codex CLI 의 공개 OAuth 클라이언트 ID (PKCE 공개 클라이언트라 비밀이 아니다).
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// 만료 이만큼 전에 미리 갱신한다.
const REFRESH_SKEW: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
}

impl Tokens {
    fn to_json(&self) -> Value {
        json!({
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "last_refresh": unix_now(),
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        Some(Self { access_token: s("access_token")?, refresh_token: s("refresh_token")? })
    }

    /// access token(JWT)의 `exp`. 해석할 수 없으면 None (그때는 401 을 받고 갱신한다).
    pub fn expires_at(&self) -> Option<u64> {
        jwt_claims(&self.access_token)?.get("exp")?.as_u64()
    }

    /// Codex 백엔드가 요구하는 계정 헤더 (JWT 의 `https://api.openai.com/auth` 클레임에서).
    pub fn account_headers(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Some(auth) = jwt_claims(&self.access_token).and_then(|c| c.get("https://api.openai.com/auth").cloned())
        else {
            return out;
        };
        if let Some(id) = auth.get("chatgpt_account_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out.push(("ChatGPT-Account-ID".into(), id.into()));
        }
        let residency = auth.get("chatgpt_data_residency").or_else(|| auth.get("chatgpt_compute_residency"));
        if let Some(r) = residency.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            out.push(("x-openai-internal-codex-residency".into(), r.into()));
        }
        out
    }

    /// 로그인한 계정의 이메일과 요금제 (표시용).
    pub fn describe(&self) -> String {
        let claims = jwt_claims(&self.access_token).unwrap_or(Value::Null);
        let auth = &claims["https://api.openai.com/auth"];
        let email = claims
            .pointer("/https:~1~1api.openai.com~1profile/email")
            .or_else(|| claims.get("email"))
            .and_then(Value::as_str);
        let plan = auth.get("chatgpt_plan_type").and_then(Value::as_str);
        match (email, plan) {
            (Some(e), Some(p)) => format!("{e} ({p})"),
            (Some(e), None) => e.to_string(),
            (None, Some(p)) => format!("요금제 {p}"),
            (None, None) => "ChatGPT 계정".into(),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 토큰 파일. 같은 프로세스 안의 동시 갱신은 뮤텍스로 막고, 다른 프로세스가 먼저 갱신했으면
/// 파일을 다시 읽어 새 토큰을 그대로 쓴다 (이미 쓴 refresh token 을 다시 보내면 로그인이 끊긴다).
pub struct CodexAuth {
    path: PathBuf,
    token_url: String,
    http: reqwest::Client,
    lock: Mutex<Option<Tokens>>,
}

impl CodexAuth {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_token_url(path, format!("{ISSUER}/oauth/token"))
    }

    /// 테스트용: 토큰 엔드포인트를 바꾼다.
    pub fn with_token_url(path: impl Into<PathBuf>, token_url: String) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .user_agent(user_agent())
            .build()
            .unwrap_or_default();
        Self { path: path.into(), token_url, http, lock: Mutex::new(None) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(path: &Path) -> Option<Tokens> {
        let text = std::fs::read_to_string(path).ok()?;
        Tokens::from_json(&serde_json::from_str(&text).ok()?)
    }

    pub fn save(path: &Path, tokens: &Tokens) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(serde_json::to_string_pretty(&tokens.to_json())?.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(tmp, path)
    }

    fn not_logged_in() -> ProviderError {
        ProviderError::Auth("ChatGPT 로그인이 필요합니다: `kkotge login codex`".into())
    }

    /// 쓸 수 있는 access token. 곧 만료되면 먼저 갱신한다.
    pub async fn access(&self) -> Result<Tokens, ProviderError> {
        let mut cached = self.lock.lock().await;
        let current = match cached.clone() {
            Some(t) => t,
            None => Self::load(&self.path).ok_or_else(Self::not_logged_in)?,
        };
        let fresh = match current.expires_at() {
            Some(exp) => exp > unix_now() + REFRESH_SKEW.as_secs(),
            None => true,
        };
        let tokens = if fresh { current } else { self.refresh_locked(&current).await? };
        *cached = Some(tokens.clone());
        Ok(tokens)
    }

    /// 401 을 받았을 때: `rejected` 를 버리고 갱신한다.
    pub async fn force_refresh(&self, rejected: &Tokens) -> Result<Tokens, ProviderError> {
        let mut cached = self.lock.lock().await;
        let current = Self::load(&self.path).ok_or_else(Self::not_logged_in)?;
        let tokens = if current.access_token != rejected.access_token {
            current // 다른 프로세스가 이미 갱신했다
        } else {
            self.refresh_locked(&current).await?
        };
        *cached = Some(tokens.clone());
        Ok(tokens)
    }

    async fn refresh_locked(&self, current: &Tokens) -> Result<Tokens, ProviderError> {
        // 다른 프로세스가 먼저 갱신했으면 그 토큰을 쓴다.
        if let Some(on_disk) = Self::load(&self.path)
            && on_disk.refresh_token != current.refresh_token
        {
            return Ok(on_disk);
        }
        let resp = self
            .http
            .post(&self.token_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", current.refresh_token.as_str()),
                ("client_id", CLIENT_ID),
            ])
            .send()
            .await
            .map_err(|e| ProviderError::Network(format!("ChatGPT 토큰 갱신: {e}")))?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if status.as_u16() == 429 {
            return Err(ProviderError::Http {
                status: 429,
                message: "ChatGPT 토큰 갱신이 한도에 걸렸습니다. 잠시 후 다시 시도하세요".into(),
                retry_after: None,
            });
        }
        if !status.is_success() {
            return Err(ProviderError::Auth(format!(
                "ChatGPT 토큰 갱신 실패 (HTTP {status}). `kkotge login codex` 로 다시 로그인하세요"
            )));
        }
        let access = body.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty());
        let Some(access) = access else {
            return Err(ProviderError::Auth("토큰 갱신 응답에 access_token 이 없습니다".into()));
        };
        let refresh = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&current.refresh_token);
        let tokens = Tokens { access_token: access.into(), refresh_token: refresh.into() };
        Self::save(&self.path, &tokens).map_err(|e| ProviderError::Auth(format!("토큰 저장 실패: {e}")))?;
        Ok(tokens)
    }
}

pub fn user_agent() -> String {
    format!("kkotge-agent/{} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS)
}

/// device code 로그인 1단계 결과.
#[derive(Clone, Debug)]
pub struct DeviceCode {
    pub verification_url: String,
    pub user_code: String,
    device_auth_id: String,
    interval: Duration,
}

/// device code 로그인. `issuer` 는 테스트에서만 바꾼다.
pub struct DeviceLogin {
    issuer: String,
    http: reqwest::Client,
}

impl Default for DeviceLogin {
    fn default() -> Self {
        Self::new(ISSUER)
    }
}

impl DeviceLogin {
    pub fn new(issuer: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .user_agent(user_agent())
            .build()
            .unwrap_or_default();
        Self { issuer: issuer.trim_end_matches('/').to_string(), http }
    }

    pub async fn start(&self) -> Result<DeviceCode, String> {
        let resp = self
            .http
            .post(format!("{}/api/accounts/deviceauth/usercode", self.issuer))
            .json(&json!({"client_id": CLIENT_ID}))
            .send()
            .await
            .map_err(|e| format!("로그인 코드 요청 실패: {e}"))?;
        if resp.status().as_u16() == 429 {
            return Err("OpenAI 가 로그인 요청을 제한했습니다 (429). 잠시 후 다시 시도하세요".into());
        }
        if !resp.status().is_success() {
            return Err(format!("로그인 코드 요청 실패: HTTP {}", resp.status()));
        }
        let v: Value = resp.json().await.map_err(|e| format!("로그인 코드 응답 해석 실패: {e}"))?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
        let interval = v
            .get("interval")
            .and_then(|i| i.as_u64().or_else(|| i.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(5)
            .max(3);
        Ok(DeviceCode {
            verification_url: format!("{}/codex/device", self.issuer),
            user_code: s("user_code").ok_or("응답에 user_code 가 없습니다")?,
            device_auth_id: s("device_auth_id").ok_or("응답에 device_auth_id 가 없습니다")?,
            interval: Duration::from_secs(interval),
        })
    }

    /// 사용자가 브라우저에서 코드를 입력할 때까지 기다렸다가 토큰을 받는다 (최대 15분).
    pub async fn wait(
        &self,
        code: &DeviceCode,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Tokens, String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
        let grant = loop {
            tokio::select! {
                _ = cancel.cancelled() => return Err("로그인을 취소했습니다".into()),
                _ = tokio::time::sleep(code.interval) => {}
            }
            if tokio::time::Instant::now() > deadline {
                return Err("15분 안에 로그인이 끝나지 않았습니다".into());
            }
            let resp = self
                .http
                .post(format!("{}/api/accounts/deviceauth/token", self.issuer))
                .json(&json!({"device_auth_id": code.device_auth_id, "user_code": code.user_code}))
                .send()
                .await;
            let Ok(resp) = resp else { continue }; // 일시적 네트워크 오류는 다시 시도
            match resp.status().as_u16() {
                200 => break resp.json::<Value>().await.map_err(|e| format!("응답 해석 실패: {e}"))?,
                403 | 404 => continue, // 아직 입력 전
                s => return Err(format!("로그인 확인 실패: HTTP {s}")),
            }
        };
        let s = |k: &str| grant.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(auth_code), Some(verifier)) = (s("authorization_code"), s("code_verifier")) else {
            return Err("로그인 응답에 authorization_code 가 없습니다".into());
        };
        let resp = self
            .http
            .post(format!("{}/oauth/token", self.issuer))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", auth_code),
                ("redirect_uri", &format!("{}/deviceauth/callback", self.issuer)),
                ("client_id", CLIENT_ID),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|e| format!("토큰 교환 실패: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("토큰 교환 실패: HTTP {}", resp.status()));
        }
        let v: Value = resp.json().await.map_err(|e| format!("토큰 응답 해석 실패: {e}"))?;
        Tokens::from_json(&v).ok_or_else(|| "토큰 응답에 access_token/refresh_token 이 없습니다".into())
    }
}

#[cfg(test)]
pub(crate) fn fake_jwt(claims: Value) -> String {
    let enc = |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    format!("{}.{}.sig", enc(&json!({"alg": "none"})), enc(&claims))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_claims_give_expiry_and_headers() {
        let t = Tokens {
            access_token: fake_jwt(json!({
                "exp": 2_000_000_000u64,
                "https://api.openai.com/auth": {"chatgpt_account_id": "acc-1", "chatgpt_plan_type": "plus", "chatgpt_compute_residency": "us"},
                "https://api.openai.com/profile": {"email": "a@b.c"}
            })),
            refresh_token: "r".into(),
        };
        assert_eq!(t.expires_at(), Some(2_000_000_000));
        let h = t.account_headers();
        assert!(h.contains(&("ChatGPT-Account-ID".into(), "acc-1".into())));
        assert!(h.contains(&("x-openai-internal-codex-residency".into(), "us".into())));
        assert_eq!(t.describe(), "a@b.c (plus)");
        let bad = Tokens { access_token: "not-a-jwt".into(), refresh_token: "r".into() };
        assert_eq!(bad.expires_at(), None);
        assert!(bad.account_headers().is_empty());
    }

    #[test]
    fn save_is_private_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("auth/codex.json");
        let t = Tokens { access_token: "a".into(), refresh_token: "r".into() };
        CodexAuth::save(&p, &t).unwrap();
        assert_eq!(CodexAuth::load(&p), Some(t));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn expired_token_is_refreshed_and_rotated() {
        use axum::{Router, routing::post};
        let new_access = fake_jwt(json!({"exp": unix_now() + 3600}));
        let body = json!({"access_token": new_access, "refresh_token": "r2"}).to_string();
        let app = Router::new().route(
            "/oauth/token",
            post(move |form: axum::extract::Form<std::collections::HashMap<String, String>>| {
                let body = body.clone();
                async move {
                    assert_eq!(form.get("grant_type").map(String::as_str), Some("refresh_token"));
                    assert_eq!(form.get("refresh_token").map(String::as_str), Some("r1"));
                    ([("content-type", "application/json")], body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("codex.json");
        let old = Tokens { access_token: fake_jwt(json!({"exp": unix_now() + 10})), refresh_token: "r1".into() };
        CodexAuth::save(&p, &old).unwrap();
        let auth = CodexAuth::with_token_url(&p, format!("http://{addr}/oauth/token"));
        let t = auth.access().await.unwrap();
        assert_eq!(t.refresh_token, "r2");
        assert_eq!(CodexAuth::load(&p).unwrap().refresh_token, "r2");
        // 두 번째 호출은 캐시를 쓴다 (서버 assert 가 r1 만 받으므로 다시 갱신하면 실패).
        assert_eq!(auth.access().await.unwrap(), t);
    }

    #[tokio::test]
    async fn missing_file_asks_for_login() {
        let dir = tempfile::tempdir().unwrap();
        let auth = CodexAuth::new(dir.path().join("none.json"));
        let e = auth.access().await.unwrap_err();
        assert!(e.to_string().contains("kkotge login codex"));
    }
}
