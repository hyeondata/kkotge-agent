//! 실제 MCP 서버를 상대로 연결·도구 등록·호출을 검증한다.
//! stdio 는 표준 라이브러리만 쓰는 Python 스크립트(`testdata/echo_server.py`)를 띄운다.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use kkotge_config::{ApprovalsConfig, Home, McpApproval, McpConfig, McpServerConfig, Secrets};
use kkotge_mcp::{McpHub, ServerStatus};
use kkotge_tools::approval::{ApprovalGate, ApprovalRequest, Approver, Decision};
use kkotge_tools::{ToolContext, ToolSettings};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|p| std::process::Command::new(p).arg("--version").output().is_ok())
}

struct Deny;
#[async_trait::async_trait]
impl Approver for Deny {
    async fn ask(&self, _req: &ApprovalRequest) -> Decision {
        Decision::Deny
    }
}

fn context(dir: &Path) -> ToolContext {
    let gate = ApprovalGate::new(&ApprovalsConfig::default(), Arc::new(Deny)).unwrap();
    ToolContext {
        session_id: "t".into(),
        home: Home::new(dir.join(".home")),
        cwd: Arc::new(std::sync::Mutex::new(dir.to_path_buf())),
        gate: Arc::new(gate),
        todos: Arc::default(),
        store: None,
        settings: Arc::new(ToolSettings::default()),
        web: Arc::default(),
        cancel: CancellationToken::new(),
        events: None,
    }
}

#[tokio::test]
async fn stdio_server_tools_are_registered_and_called() {
    let Some(py) = python() else {
        eprintln!("python 이 없어 건너뜀");
        return;
    };
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/echo_server.py");
    let mut servers = BTreeMap::new();
    servers.insert(
        "echo".to_string(),
        McpServerConfig {
            command: Some(py.into()),
            args: vec![script.into()],
            env: [("CUSTOM".to_string(), "${KKOTGE_TEST_CUSTOM}".to_string())].into(),
            exclude_tools: vec![],
            ..Default::default()
        },
    );
    servers
        .insert("off".to_string(), McpServerConfig { enabled: false, command: Some("x".into()), ..Default::default() });
    servers.insert(
        "broken".to_string(),
        McpServerConfig { command: Some("/nonexistent/kkotge-mcp".into()), ..Default::default() },
    );
    let cfg = McpConfig { servers, ..Default::default() };
    let secrets = Secrets::from_map([("KKOTGE_TEST_CUSTOM".to_string(), "v1".to_string())].into_iter().collect());
    let dir = tempfile::tempdir().unwrap();
    // 자식 프로세스에 API 키가 새지 않는지 보려고 현재 프로세스에 넣어 둔다.
    // SAFETY: 이 테스트 바이너리에서 환경변수를 읽고 쓰는 다른 스레드는 이 시점에 없다.
    unsafe { std::env::set_var("OPENAI_API_KEY", "sk-should-not-leak") };
    let hub = McpHub::connect(&cfg, &secrets, Some(&dir.path().join("logs"))).await;

    let reports: BTreeMap<_, _> = hub.reports().iter().map(|r| (r.name.as_str(), r.status.clone())).collect();
    assert_eq!(reports["echo"], ServerStatus::Connected { server: "echo-server 1.0".into(), tools: 3 });
    assert_eq!(reports["off"], ServerStatus::Disabled);
    assert!(
        matches!(&reports["broken"], ServerStatus::Failed(e) if e.contains("실행 실패")),
        "{:?}",
        reports["broken"]
    );

    let tools = hub.tools();
    let get = |n: &str| tools.iter().find(|t| t.spec().name == n).unwrap().clone();
    let echo = get("mcp__echo__echo");
    assert!(echo.read_only());
    assert_eq!(echo.toolset(), "mcp");
    assert!(echo.spec().description.starts_with("[MCP 서버 `echo`]"));

    let cx = context(dir.path());
    assert_eq!(echo.call(json!({"text": "안녕"}), &cx).await.unwrap(), "echo: 안녕");
    let env = get("mcp__echo__env").call(json!({}), &cx).await.unwrap();
    assert_eq!(env, "custom=v1 leaked=");
    // boom 은 destructiveHint: 기본 승인 정책에서 승인자가 거부하면 호출하지 않는다.
    let e = get("mcp__echo__boom").call(json!({}), &cx).await.unwrap_err();
    assert!(e.0.contains("거부"), "{}", e.0);
}

#[tokio::test]
async fn tool_errors_and_filters() {
    let Some(py) = python() else { return };
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/echo_server.py");
    let server = McpServerConfig {
        command: Some(py.into()),
        args: vec![script.into()],
        include_tools: vec!["echo".into(), "boom".into()],
        approval: McpApproval::Auto,
        ..Default::default()
    };
    let cfg = McpConfig { servers: [("e".to_string(), server)].into(), ..Default::default() };
    let hub = McpHub::connect(&cfg, &Secrets::default(), None).await;
    let names: Vec<String> = hub.tools().iter().map(|t| t.spec().name).collect();
    assert_eq!(names, ["mcp__e__echo", "mcp__e__boom"]);
    let dir = tempfile::tempdir().unwrap();
    let boom = hub.tools().iter().find(|t| t.spec().name == "mcp__e__boom").unwrap();
    assert_eq!(boom.call(json!({}), &context(dir.path())).await.unwrap_err().0, "boom failed");
}

/// Streamable HTTP: JSON 응답만 하는 최소 서버. 세션 ID·인증 헤더·사용자 헤더를 확인한다.
#[tokio::test]
async fn http_server_with_headers() {
    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use serde_json::Value;

    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));
    let s = seen.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, body: String| {
            let s = s.clone();
            async move {
                let msg: Value = serde_json::from_str(&body).unwrap();
                let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                s.lock().unwrap().push((
                    msg["method"].as_str().unwrap_or("").to_string(),
                    h("authorization"),
                    h("x-team"),
                ));
                let Some(id) = msg.get("id").cloned() else {
                    return StatusCode::ACCEPTED.into_response();
                };
                let result = match msg["method"].as_str().unwrap_or("") {
                    "initialize" => {
                        json!({"protocolVersion": msg["params"]["protocolVersion"], "capabilities": {"tools": {}},
                                           "serverInfo": {"name": "http-srv", "version": "2"}})
                    }
                    "tools/list" => json!({"tools": [{"name": "add", "inputSchema": {"type": "object"},
                                                      "annotations": {"readOnlyHint": true}}]}),
                    "tools/call" => {
                        let a = &msg["params"]["arguments"];
                        let sum = a["a"].as_i64().unwrap_or(0) + a["b"].as_i64().unwrap_or(0);
                        json!({"content": [{"type": "text", "text": sum.to_string()}]})
                    }
                    _ => json!({}),
                };
                (
                    [("content-type", "application/json"), ("mcp-session-id", "sess-1")],
                    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
                )
                    .into_response()
            }
        })
        .get(|| async { StatusCode::METHOD_NOT_ALLOWED })
        .delete(|| async { StatusCode::OK }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let server = McpServerConfig {
        url: Some(format!("http://{addr}/mcp")),
        headers: [
            ("Authorization".to_string(), "Bearer ${KKOTGE_TEST_TOKEN}".to_string()),
            ("X-Team".to_string(), "data".to_string()),
        ]
        .into(),
        ..Default::default()
    };
    let cfg = McpConfig { servers: [("calc".to_string(), server)].into(), ..Default::default() };
    let secrets = Secrets::from_map([("KKOTGE_TEST_TOKEN".to_string(), "tok-1".to_string())].into_iter().collect());
    let hub = McpHub::connect(&cfg, &secrets, None).await;
    assert_eq!(
        hub.reports()[0].status,
        ServerStatus::Connected { server: "http-srv 2".into(), tools: 1 },
        "{:?}",
        hub.reports()
    );
    let dir = tempfile::tempdir().unwrap();
    let add = &hub.tools()[0];
    assert_eq!(add.spec().name, "mcp__calc__add");
    assert_eq!(add.call(json!({"a": 2, "b": 40}), &context(dir.path())).await.unwrap(), "42");
    let seen = seen.lock().unwrap();
    assert!(seen.iter().any(|(m, _, _)| m == "tools/call"));
    assert!(seen.iter().all(|(_, auth, team)| auth == "Bearer tok-1" && team == "data"), "{seen:?}");
}
