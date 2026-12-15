//! 웹 서버 API: 인증·Host·CSRF 검사, SSE 로 턴 진행, 브라우저 승인, 중단.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kkotge_agent::{Agent, AgentSettings, Runtime};
use kkotge_config::{ApiKind, CompressionConfig, Config, Home, Secrets};
use kkotge_core::{Message, ToolCall, Usage};
use kkotge_providers::{DeltaSink, ModelRequest, ModelResponse, Provider, ProviderError, StopReason, StreamDelta};
use kkotge_server::{AppState, ServerOptions};
use kkotge_store::Store;
use kkotge_tools::{ApprovalRequest, Approver, Decision, ToolRegistry};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

type Step = Box<dyn Fn() -> Message + Send + Sync>;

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
        _req: ModelRequest<'_>,
        on_delta: DeltaSink<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError> {
        let step = self.steps.lock().unwrap().pop_front().expect("스크립트 끝");
        let message = step();
        if let Some(t) = message.text().lines().next().filter(|_| message.tool_calls().is_empty()) {
            on_delta(StreamDelta::Text(t.to_string()));
        }
        let stop = if message.tool_calls().is_empty() { StopReason::EndTurn } else { StopReason::ToolUse };
        Ok(ModelResponse {
            message,
            stop,
            usage: Usage { input_tokens: 7, output_tokens: 3, ..Default::default() },
            model: "m".into(),
        })
    }
}

struct NeverAsked;
#[async_trait]
impl Approver for NeverAsked {
    async fn ask(&self, _: &ApprovalRequest) -> Decision {
        panic!("웹 세션은 전역 승인자를 쓰면 안 된다")
    }
}

fn terminal(id: &str, cmd: &str) -> Message {
    Message::Assistant {
        content: None,
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: "terminal".into(),
            arguments: json!({"command": cmd}).to_string(),
        }],
        reasoning: None,
        provider_raw: None,
    }
}

struct Server {
    base: String,
    token: String,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
    cwd: std::path::PathBuf,
}

async fn start(steps: Vec<Step>) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut cfg = Config::default();
    cfg.tools.enabled = vec!["files".into(), "terminal".into(), "skills".into()];
    let runtime = Runtime {
        cfg,
        home: Home::new(dir.path().join("home")),
        secrets: Secrets::from_map(Default::default()),
        store: Some(Store::open_in_memory().unwrap()),
        approver: Arc::new(NeverAsked),
        mcp: Arc::default(),
    };
    let agent = Agent {
        provider: Arc::new(Scripted { steps: Mutex::new(steps.into()) }),
        model: "m".into(),
        tools: Arc::new(ToolRegistry::builtin(&runtime.cfg.tools.enabled, 100_000)),
        settings: AgentSettings {
            max_iterations: 5,
            max_parallel_tools: 2,
            max_retries: 0,
            max_tokens: None,
            context_window: 100_000,
            compression: CompressionConfig { enabled: false, ..Default::default() },
        },
        store: runtime.store.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let opts = ServerOptions {
        addr,
        provider: "scripted".into(),
        model: "m".into(),
        cwd: cwd.clone(),
        token: None,
        approval_timeout: Duration::from_secs(30),
    };
    let state = AppState::new(Arc::new(runtime), Arc::new(agent), &opts);
    let token = state.token().to_string();
    tokio::spawn(async move { axum::serve(listener, kkotge_server::router(state)).await.unwrap() });
    let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    Server { base: format!("http://{addr}"), token, http, _dir: dir, cwd }
}

impl Server {
    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http.get(format!("{}{path}", self.base)).bearer_auth(&self.token)
    }
    fn post(&self, path: &str, body: Value) -> reqwest::RequestBuilder {
        self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).header("X-Kkotge", "1").json(&body)
    }
}

/// SSE 응답에서 `data:` 줄을 JSON 으로 하나씩 읽는다.
struct Sse {
    resp: reqwest::Response,
    buf: String,
}

impl Sse {
    async fn open(s: &Server, id: &str) -> Self {
        let resp = s.get(&format!("/api/sessions/{id}/events")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        Self { resp, buf: String::new() }
    }
    async fn next(&mut self) -> Value {
        loop {
            if let Some(pos) = self.buf.find("\n\n") {
                let frame: String = self.buf.drain(..pos + 2).collect();
                if let Some(data) = frame.lines().find_map(|l| l.strip_prefix("data: ")) {
                    return serde_json::from_str(data).unwrap();
                }
                continue;
            }
            let chunk = tokio::time::timeout(Duration::from_secs(10), self.resp.chunk())
                .await
                .expect("이벤트 대기 시간 초과")
                .unwrap()
                .expect("스트림 종료");
            self.buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
    async fn until(&mut self, ty: &str) -> (Value, Vec<Value>) {
        let mut seen = Vec::new();
        loop {
            let v = self.next().await;
            if v["type"] == ty {
                return (v, seen);
            }
            seen.push(v);
        }
    }
}

#[tokio::test]
async fn auth_host_and_csrf_checks() {
    let s = start(vec![]).await;
    let url = |p: &str| format!("{}{p}", s.base);

    // 토큰 없음 / 잘못된 토큰
    assert_eq!(s.http.get(url("/api/info")).send().await.unwrap().status(), 401);
    assert_eq!(s.http.get(url("/")).send().await.unwrap().status(), 401);
    assert_eq!(s.http.get(url("/?token=nope")).send().await.unwrap().status(), 401);
    assert_eq!(s.http.get(url("/api/info")).bearer_auth("nope").send().await.unwrap().status(), 401);

    // 토큰 주소 → 쿠키 → 화면
    let r = s.http.get(url(&format!("/?token={}", s.token))).send().await.unwrap();
    assert!(r.status().is_redirection());
    let cookie = r.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    let pair = cookie.split(';').next().unwrap().to_string();
    let page = s.http.get(url("/")).header("cookie", &pair).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("script-src 'self'"));
    assert!(page.text().await.unwrap().contains("/assets/app.js"));
    let info: Value = s.http.get(url("/api/info")).header("cookie", &pair).send().await.unwrap().json().await.unwrap();
    assert_eq!(info["model"], "m");
    assert_eq!(s.http.get(url("/assets/app.js")).header("cookie", &pair).send().await.unwrap().status(), 200);

    // DNS 리바인딩: 다른 Host
    let r = s.get("/api/info").header("host", "evil.example:80").send().await.unwrap();
    assert_eq!(r.status(), 403);

    // CSRF: X-Kkotge 없음, 다른 Origin
    let r = s.http.post(url("/api/sessions")).bearer_auth(&s.token).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = s.post("/api/sessions", json!({})).header("origin", "http://evil.example").send().await.unwrap();
    assert_eq!(r.status(), 403);
    let same_origin = s.base.clone();
    let r = s.post("/api/sessions", json!({})).header("origin", same_origin).send().await.unwrap();
    assert_eq!(r.status(), 200);

    // 잘못된 세션 ID
    assert_eq!(s.get("/api/sessions/..%2f..%2fetc").send().await.unwrap().status(), 404);
    assert_eq!(s.get(&format!("/api/sessions/{}", "a".repeat(32))).send().await.unwrap().status(), 404);
}

#[tokio::test]
async fn turn_with_browser_approval() {
    let s = start(vec![
        Box::new(|| terminal("t1", "rm -r build")),
        Box::new(|| Message::assistant_text("build 디렉터리를 지웠습니다")),
    ])
    .await;
    std::fs::create_dir_all(s.cwd.join("build/x")).unwrap();

    let id = s.post("/api/sessions", json!({})).send().await.unwrap().json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut sse = Sse::open(&s, &id).await;
    assert_eq!(sse.next().await, json!({"type": "hello", "running": false}));

    let r = s.post(&format!("/api/sessions/{id}/messages"), json!({"text": "build 지워줘"})).send().await.unwrap();
    assert_eq!(r.status(), 202);
    // 실행 중에 또 보내면 거부
    let busy = s.post(&format!("/api/sessions/{id}/messages"), json!({"text": "또"})).send().await.unwrap();
    assert_eq!(busy.status(), 409);

    let (approval, before) = sse.until("approval").await;
    assert_eq!(before[0], json!({"type": "turn_start", "text": "build 지워줘"}));
    assert!(before.iter().any(|e| e["type"] == "tool_start" && e["name"] == "terminal"));
    assert_eq!(approval["tool"], "terminal");
    assert!(approval["detail"].as_str().unwrap().contains("rm -r build"));
    assert!(s.cwd.join("build").exists(), "승인 전에는 실행되지 않는다");

    // 실행 중에도 이력을 읽을 수 있고, 대기 중 승인이 보인다
    let snap: Value = s.get(&format!("/api/sessions/{id}")).send().await.unwrap().json().await.unwrap();
    assert_eq!(snap["running"], true);
    assert_eq!(snap["pending_approvals"][0]["id"], approval["id"]);

    let aid = approval["id"].as_u64().unwrap();
    let r = s.post(&format!("/api/sessions/{id}/approvals/{aid}"), json!({"decision": "once"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    // 두 번 답하면 404
    let r = s.post(&format!("/api/sessions/{id}/approvals/{aid}"), json!({"decision": "once"})).send().await.unwrap();
    assert_eq!(r.status(), 404);

    let (end, during) = sse.until("turn_end").await;
    assert!(during.iter().any(|e| e["type"] == "approval_resolved" && e["decision"] == "once"));
    assert!(during.iter().any(|e| e["type"] == "tool_end" && e["ok"] == true));
    assert!(during.iter().any(|e| e["type"] == "text" && e["text"] == "build 디렉터리를 지웠습니다"));
    assert_eq!(end["outcome"], "completed");
    assert_eq!(end["usage"]["input"], 14);
    assert!(!s.cwd.join("build").exists());

    let hist: Value = s.get(&format!("/api/sessions/{id}")).send().await.unwrap().json().await.unwrap();
    let roles: Vec<&str> = hist["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    let list: Value = s.get("/api/sessions").send().await.unwrap().json().await.unwrap();
    assert_eq!(list[0]["id"], id.as_str());
    assert_eq!(list[0]["title"], "build 지워줘");
}

#[tokio::test]
async fn cancel_denies_pending_approval() {
    let s = start(vec![Box::new(|| terminal("t1", "rm -r build"))]).await;
    std::fs::create_dir_all(s.cwd.join("build")).unwrap();
    let id = s.post("/api/sessions", json!({})).send().await.unwrap().json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut sse = Sse::open(&s, &id).await;
    s.post(&format!("/api/sessions/{id}/messages"), json!({"text": "지워"})).send().await.unwrap();
    sse.until("approval").await;

    let r: Value = s.post(&format!("/api/sessions/{id}/cancel"), json!({})).send().await.unwrap().json().await.unwrap();
    assert_eq!(r["cancelled"], true);
    let (end, during) = sse.until("turn_end").await;
    assert!(during.iter().any(|e| e["type"] == "approval_resolved" && e["decision"] == "deny"));
    assert_eq!(end["outcome"], "interrupted");
    assert!(s.cwd.join("build").exists(), "거부된 명령은 실행되지 않는다");

    // 새로 접속한 쪽은 hello 로 실행 상태를 받는다
    let mut again = Sse::open(&s, &id).await;
    assert_eq!(again.next().await["running"], false);
}

#[tokio::test]
async fn slash_skill_is_expanded() {
    let s = start(vec![Box::new(|| Message::assistant_text("체크리스트 확인"))]).await;
    let skill_dir = s.cwd.join(".kkotge/skills/release");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: release\ndescription: 릴리스 절차\n---\n1. 변경 기록 확인\n",
    )
    .unwrap();

    let skills: Value = s.get("/api/skills").send().await.unwrap().json().await.unwrap();
    assert_eq!(skills[0]["name"], "release");

    let id = s.post("/api/sessions", json!({})).send().await.unwrap().json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut sse = Sse::open(&s, &id).await;
    s.post(&format!("/api/sessions/{id}/messages"), json!({"text": "/release v0.2"})).send().await.unwrap();
    let (start, _) = sse.until("turn_start").await;
    let text = start["text"].as_str().unwrap();
    assert!(text.contains("`release` 스킬을 실행했습니다") && text.contains("1. 변경 기록 확인"));
    assert!(text.ends_with("요청: v0.2"));
    sse.until("turn_end").await;
}
