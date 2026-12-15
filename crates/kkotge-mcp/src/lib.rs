//! MCP 클라이언트: 설정한 MCP 서버에 연결해 그 도구를 kkotge 도구로 등록한다.
//!
//! - 전송: stdio 자식 프로세스(`command`) 또는 Streamable HTTP(`url`). 공식 Rust SDK `rmcp` 를 쓴다.
//! - 도구 이름: `mcp__<서버>__<도구>` (영문·숫자·`_`·`-` 만, 64자 이하). 툴셋은 `mcp`.
//! - 읽기 전용: 서버가 `readOnlyHint: true` 로 표시한 도구만 병렬 실행한다.
//! - 승인: 서버별 `approval` (기본 `destructive`: `destructiveHint: true` 인 도구만 묻는다).
//! - 연결은 세션 시작 때 한 번, 서버들을 동시에 연결한다. 실패한 서버는 건너뛰고 이유를 남긴다.
//! - 자식 프로세스에는 모델 API 키 환경변수를 넘기지 않고, stderr 는 `~/.kkotge/logs/mcp-<서버>.log` 로 보낸다.

mod result;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kkotge_config::{McpApproval, McpConfig, McpServerConfig, Secrets};
use kkotge_core::ToolSpec;
use kkotge_tools::{Tool, ToolContext, ToolError, ToolResult};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};

pub use result::format_result;

/// 모델 프로바이더들이 공통으로 받는 도구 이름 최대 길이.
const MAX_TOOL_NAME: usize = 64;

/// `${이름}` 을 환경변수·`.env` 값으로 바꾼다. 없는 이름은 오류.
pub fn expand(value: &str, secrets: &Secrets) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').ok_or_else(|| format!("`{value}`: 닫는 `}}` 가 없습니다"))?;
        let name = &after[..end];
        let v = secrets.get(name).ok_or_else(|| format!("`${{{name}}}` 가 설정되지 않았습니다 (환경변수나 .env)"))?;
        out.push_str(&v);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

/// `mcp__<서버>__<도구>`. 너무 길면 자르고 짧은 해시를 붙여 겹치지 않게 한다.
pub fn wire_name(server: &str, tool: &str) -> String {
    let name = format!("mcp__{}__{}", sanitize(server), sanitize(tool));
    if name.len() <= MAX_TOOL_NAME {
        return name;
    }
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    format!("{}_{:08x}", &name[..MAX_TOOL_NAME - 9], hash as u32)
}

type Service = RunningService<RoleClient, ClientConfig>;

/// 연결된 서버 하나. 도구들이 `Arc` 로 나눠 가지며, 마지막 참조가 사라지면 연결을 닫는다.
struct Connection {
    service: Service,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerStatus {
    Connected { server: String, tools: usize },
    Failed(String),
    Disabled,
}

#[derive(Clone, Debug)]
pub struct ServerReport {
    pub name: String,
    pub transport: String,
    pub status: ServerStatus,
    /// 등록한 도구의 원래 이름.
    pub tool_names: Vec<String>,
}

/// 연결된 MCP 서버들과 그 도구.
#[derive(Default)]
pub struct McpHub {
    tools: Vec<Arc<dyn Tool>>,
    reports: Vec<ServerReport>,
}

impl McpHub {
    /// 설정의 서버들에 동시에 연결한다. 실패한 서버는 보고서에만 남는다.
    pub async fn connect(cfg: &McpConfig, secrets: &Secrets, log_dir: Option<&Path>) -> Self {
        let startup = Duration::from_secs(cfg.startup_timeout_secs.max(1));
        let futures = cfg.servers.iter().map(|(name, server)| async move {
            if !server.enabled {
                return (name.clone(), transport_label(server), Err(None));
            }
            let fut = connect_one(name, server, cfg, secrets, log_dir);
            let result = match tokio::time::timeout(startup, fut).await {
                Ok(r) => r.map_err(Some),
                Err(_) => Err(Some(format!("{}초 안에 연결되지 않았습니다", startup.as_secs()))),
            };
            (name.clone(), transport_label(server), result)
        });
        let mut hub = McpHub::default();
        for (name, transport, result) in futures::future::join_all(futures).await {
            let report = match result {
                Ok((server, tools)) => {
                    let tool_names = tools.iter().map(|t| t.original.clone()).collect();
                    let status = ServerStatus::Connected { server, tools: tools.len() };
                    hub.tools.extend(tools.into_iter().map(|t| t as Arc<dyn Tool>));
                    ServerReport { name, transport, status, tool_names }
                }
                Err(None) => ServerReport { name, transport, status: ServerStatus::Disabled, tool_names: vec![] },
                Err(Some(e)) => {
                    tracing::warn!(server = %name, error = %e, "MCP 서버 연결 실패");
                    ServerReport { name, transport, status: ServerStatus::Failed(e), tool_names: vec![] }
                }
            };
            hub.reports.push(report);
        }
        hub
    }

    /// 등록할 도구 (서버 이름순, 서버 안에서는 서버가 준 순서).
    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn reports(&self) -> &[ServerReport] {
        &self.reports
    }
}

fn transport_label(s: &McpServerConfig) -> String {
    match (&s.command, &s.url) {
        (Some(c), _) => format!("stdio: {c}"),
        (None, Some(u)) => format!("http: {u}"),
        (None, None) => "설정 오류".into(),
    }
}

fn client_info() -> ClientConfig {
    ClientConfig::new(ClientCapabilities::default(), Implementation::new("kkotge-agent", env!("CARGO_PKG_VERSION")))
}

async fn connect_one(
    name: &str,
    server: &McpServerConfig,
    cfg: &McpConfig,
    secrets: &Secrets,
    log_dir: Option<&Path>,
) -> Result<(String, Vec<Arc<McpTool>>), String> {
    let service: Service = match (&server.command, &server.url) {
        (Some(_), Some(_)) => return Err("command 와 url 중 하나만 설정하세요".into()),
        (None, None) => return Err("command 나 url 이 필요합니다".into()),
        (Some(command), None) => {
            let mut cmd = tokio::process::Command::new(expand(command, secrets)?);
            for a in &server.args {
                cmd.arg(expand(a, secrets)?);
            }
            for key in kkotge_tools::terminal::SCRUBBED_ENV {
                cmd.env_remove(key);
            }
            for (k, v) in &server.env {
                cmd.env(k, expand(v, secrets)?);
            }
            if let Some(dir) = &server.cwd {
                cmd.current_dir(expand(dir, secrets)?);
            }
            let stderr = stderr_sink(log_dir, name);
            let (transport, _) = rmcp::transport::TokioChildProcess::builder(cmd)
                .stderr(stderr)
                .spawn()
                .map_err(|e| format!("`{command}` 실행 실패: {e}"))?;
            client_info().serve(transport).await.map_err(|e| format!("초기화 실패: {e}"))?
        }
        (None, Some(url)) => {
            use rmcp::transport::StreamableHttpClientTransport;
            use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
            let mut config = StreamableHttpClientTransportConfig::with_uri(expand(url, secrets)?);
            let mut custom = std::collections::HashMap::new();
            for (k, v) in &server.headers {
                let v = expand(v, secrets)?;
                if k.eq_ignore_ascii_case("authorization") {
                    // rmcp 는 auth_header 에 "Bearer " 를 붙인다: 이미 붙어 있으면 떼어 넘긴다.
                    let token = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")).unwrap_or(&v);
                    config = config.auth_header(token.to_string());
                    continue;
                }
                let name = k.parse().map_err(|_| format!("헤더 이름 `{k}` 이 올바르지 않습니다"))?;
                let value = v.parse().map_err(|_| format!("헤더 `{k}` 값이 올바르지 않습니다"))?;
                custom.insert(name, value);
            }
            config = config.custom_headers(custom);
            let transport = StreamableHttpClientTransport::from_config(config);
            client_info().serve(transport).await.map_err(|e| format!("초기화 실패: {e}"))?
        }
    };
    let server_label = service
        .peer_info()
        .and_then(|i| i.server_info.as_ref().map(|s| format!("{} {}", s.name, s.version)))
        .unwrap_or_else(|| name.to_string());
    let listed = service.list_all_tools().await.map_err(|e| format!("도구 목록을 받지 못했습니다: {e}"))?;
    let conn = Arc::new(Connection { service });
    let timeout = Duration::from_secs(server.timeout_secs.unwrap_or(cfg.call_timeout_secs).max(1));
    let mut seen = BTreeMap::new();
    let mut tools = Vec::new();
    for t in listed {
        let original = t.name.to_string();
        if (!server.include_tools.is_empty() && !server.include_tools.contains(&original))
            || server.exclude_tools.contains(&original)
        {
            continue;
        }
        let wire = wire_name(name, &original);
        if seen.insert(wire.clone(), ()).is_some() {
            tracing::warn!(server = name, tool = %original, "정규화한 도구 이름이 겹쳐 건너뜀");
            continue;
        }
        let mut parameters = Value::Object((*t.input_schema).clone());
        if parameters.get("type").is_none() {
            parameters["type"] = json!("object");
        }
        let annotations = t.annotations.as_ref();
        let description = t.description.as_deref().unwrap_or("").trim();
        tools.push(Arc::new(McpTool {
            conn: conn.clone(),
            server: name.to_string(),
            original,
            spec: ToolSpec {
                name: wire,
                description: format!("[MCP 서버 `{name}`] {description}").trim_end().to_string(),
                parameters,
            },
            read_only: annotations.and_then(|a| a.read_only_hint) == Some(true),
            destructive: annotations.and_then(|a| a.destructive_hint) == Some(true),
            approval: server.approval,
            timeout,
        }));
    }
    Ok((server_label, tools))
}

fn stderr_sink(log_dir: Option<&Path>, name: &str) -> std::process::Stdio {
    let Some(dir) = log_dir else { return std::process::Stdio::null() };
    let path: PathBuf = dir.join(format!("mcp-{}.log", sanitize(name)));
    let file =
        std::fs::create_dir_all(dir).and_then(|_| std::fs::OpenOptions::new().create(true).append(true).open(&path));
    match file {
        Ok(f) => f.into(),
        Err(_) => std::process::Stdio::null(),
    }
}

pub struct McpTool {
    conn: Arc<Connection>,
    server: String,
    original: String,
    spec: ToolSpec,
    read_only: bool,
    destructive: bool,
    approval: McpApproval,
    timeout: Duration,
}

impl McpTool {
    fn needs_approval(&self) -> Option<&'static str> {
        match self.approval {
            McpApproval::Auto => None,
            McpApproval::Destructive => self.destructive.then_some("서버가 파괴적 작업으로 표시한 MCP 도구"),
            McpApproval::Ask => (!self.read_only).then_some("읽기 전용이 아닌 MCP 도구"),
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn toolset(&self) -> &'static str {
        "mcp"
    }
    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        if let Some(reason) = self.needs_approval() {
            let detail = format!("{} {}", self.spec.name, args);
            cx.gate.require(&self.spec.name, &detail, reason).await.map_err(ToolError)?;
        }
        let arguments = match args {
            Value::Object(map) => map,
            Value::Null => Default::default(),
            other => return Err(ToolError(format!("인자는 JSON 객체여야 합니다: {other}"))),
        };
        let params = CallToolRequestParams::new(self.original.clone()).with_arguments(arguments);
        let call = self.conn.service.call_tool(params);
        let result = tokio::select! {
            _ = cx.cancel.cancelled() => return Err(ToolError("취소됨".into())),
            r = tokio::time::timeout(self.timeout, call) => r,
        };
        let result = result
            .map_err(|_| {
                ToolError(format!(
                    "MCP 서버 `{}` 가 {}초 안에 응답하지 않았습니다",
                    self.server,
                    self.timeout.as_secs()
                ))
            })?
            .map_err(|e| ToolError(format!("MCP 서버 `{}` 호출 실패: {e}", self.server)))?;
        let value = serde_json::to_value(&result).map_err(|e| ToolError(e.to_string()))?;
        let (text, is_error) = format_result(&value);
        if is_error { Err(ToolError(text)) } else { Ok(text) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized_and_bounded() {
        assert_eq!(wire_name("github", "create_issue"), "mcp__github__create_issue");
        assert_eq!(wire_name("my server", "a.b/c"), "mcp__my_server__a_b_c");
        let long = wire_name("server", &"x".repeat(100));
        assert_eq!(long.len(), MAX_TOOL_NAME);
        assert_ne!(long, wire_name("server", &"x".repeat(99)));
    }

    #[test]
    fn expands_variables() {
        let s = Secrets::from_map([("TOK".to_string(), "abc".to_string())].into_iter().collect());
        assert_eq!(expand("Bearer ${TOK}!", &s).unwrap(), "Bearer abc!");
        assert_eq!(expand("plain", &s).unwrap(), "plain");
        assert!(expand("${KKOTGE_SURELY_MISSING_VAR}", &s).is_err());
        assert!(expand("${TOK", &s).is_err());
    }
}
