//! 웹 UI 서버 (`kkotge serve`).
//!
//! axum 서버가 브라우저 화면(HTML·JS·CSS 를 실행 파일에 포함, Node.js·빌드 단계 없음)과 JSON API 를 낸다.
//! 대화는 REPL 과 같은 [`Runtime`]·[`Agent`]·세션 저장소를 쓰므로 터미널과 브라우저에서 같은 세션을 이어갈 수 있다.
//!
//! 보안 (에이전트가 셸 명령을 실행할 수 있으므로 기본값을 좁게 둔다):
//! - 기본 주소 127.0.0.1. 시작할 때 무작위 토큰이 든 주소를 출력하고, 그 주소로 열면 HttpOnly·SameSite=Strict
//!   쿠키를 심는다. 모든 API 는 쿠키 또는 `Authorization: Bearer <토큰>` 이 있어야 한다.
//! - Host 헤더 검사 (DNS 리바인딩 방지): 루프백으로 열면 `127.0.0.1`·`localhost`·`[::1]` 만.
//! - 상태를 바꾸는 요청은 `X-Kkotge: 1` 헤더와 같은 출처(Origin)를 요구한다 (CSRF 방지).
//! - 위험 명령 승인은 그 세션 화면으로 보내고 답을 기다린다 (시간 초과 시 거부).

pub mod live;
pub mod wire;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::{Stream, StreamExt};
use kkotge_agent::{Agent, Runtime};
use kkotge_tools::{ApprovalGate, Decision};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::live::{LiveSession, WebApprover};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const STYLE_CSS: &str = include_str!("../assets/style.css");
const COOKIE: &str = "kkotge_token";
const CSRF_HEADER: &str = "x-kkotge";

pub struct AppState {
    pub runtime: Arc<Runtime>,
    pub agent: Arc<Agent>,
    pub provider: String,
    pub model: String,
    token: String,
    /// 허용할 Host 헤더 값. None 이면 검사하지 않는다 (사용자가 루프백이 아닌 주소로 열었을 때).
    allowed_hosts: Option<Vec<String>>,
    /// 새 세션의 작업 디렉터리.
    pub cwd: PathBuf,
    pub approval_timeout: Duration,
    live: Mutex<HashMap<String, Arc<LiveSession>>>,
}

pub struct ServerOptions {
    pub addr: SocketAddr,
    pub provider: String,
    pub model: String,
    pub cwd: PathBuf,
    /// 없으면 무작위로 만든다.
    pub token: Option<String>,
    pub approval_timeout: Duration,
}

/// 추측할 수 없는 토큰 (UUID v4 두 개, 244비트 난수).
pub fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

impl AppState {
    pub fn new(runtime: Arc<Runtime>, agent: Arc<Agent>, opts: &ServerOptions) -> Arc<Self> {
        let port = opts.addr.port();
        let allowed_hosts = opts.addr.ip().is_loopback().then(|| {
            vec![
                format!("127.0.0.1:{port}"),
                format!("localhost:{port}"),
                format!("[::1]:{port}"),
                // 포트를 생략한 Host (기본 포트로 프록시한 경우)
                "127.0.0.1".into(),
                "localhost".into(),
                "[::1]".into(),
            ]
        });
        Arc::new(Self {
            runtime,
            agent,
            provider: opts.provider.clone(),
            model: opts.model.clone(),
            token: opts.token.clone().unwrap_or_else(new_token),
            allowed_hosts,
            cwd: opts.cwd.clone(),
            approval_timeout: opts.approval_timeout,
            live: Mutex::default(),
        })
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    fn live_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<LiveSession>>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn attach(&self, mut session: kkotge_agent::Session) -> Result<Arc<LiveSession>, ApiError> {
        let (tx, _) = broadcast::channel(2048);
        let approver = Arc::new(WebApprover::new(tx.clone(), self.approval_timeout));
        let gate = ApprovalGate::new(&self.runtime.cfg.approvals, approver.clone())
            .map_err(|e| ApiError::internal(format!("approvals 정규식 오류: {e}")))?;
        session.tools.gate = Arc::new(gate);
        let live = Arc::new(LiveSession::new(session, tx, approver));
        self.live_map().insert(live.id.clone(), live.clone());
        Ok(live)
    }

    async fn get_live(&self, id: &str) -> Result<Arc<LiveSession>, ApiError> {
        if let Some(l) = self.live_map().get(id) {
            return Ok(l.clone());
        }
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::not_found("세션 ID 형식이 아닙니다"));
        }
        let session = self.runtime.resume_session(id).await.map_err(|e| ApiError::not_found(e.to_string()))?;
        if session.id != id {
            return Err(ApiError::not_found("세션이 없습니다"));
        }
        // 동시에 두 요청이 불러왔다면 먼저 등록된 것을 쓴다.
        if let Some(l) = self.live_map().get(id) {
            return Ok(l.clone());
        }
        self.attach(session)
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, m: impl Into<String>) -> Self {
        Self { status, message: m.into() }
    }
    fn not_found(m: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, m)
    }
    fn bad_request(m: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, m)
    }
    fn internal(m: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, m)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error": self.message}))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

pub fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/info", get(info))
        .route("/api/skills", get(skills))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/sessions/{id}", get(get_session))
        .route("/api/sessions/{id}/messages", post(send_message))
        .route("/api/sessions/{id}/cancel", post(cancel))
        .route("/api/sessions/{id}/events", get(events))
        .route("/api/sessions/{id}/approvals/{aid}", post(approve))
        .route("/assets/app.js", get(|| async { asset(APP_JS, "text/javascript; charset=utf-8") }))
        .route("/assets/style.css", get(|| async { asset(STYLE_CSS, "text/css; charset=utf-8") }))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));
    Router::new()
        .route("/", get(index))
        .merge(api)
        .layer(middleware::from_fn_with_state(state.clone(), check_host))
        .with_state(state)
}

/// 서버를 열고 Ctrl+C 까지 기다린다. 열린 뒤 `on_ready(접속 주소)` 를 부른다.
pub async fn serve(state: Arc<AppState>, addr: SocketAddr, on_ready: impl FnOnce(String)) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    let host = if local.ip().is_unspecified() || local.ip().is_loopback() {
        format!("127.0.0.1:{}", local.port())
    } else {
        local.to_string()
    };
    on_ready(format!("http://{host}/?token={}", state.token));
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
}

fn asset(body: &'static str, ctype: &'static str) -> Response {
    ([(header::CONTENT_TYPE, ctype), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == COOKIE).then(|| v.to_string())
    })
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(|s| s.trim().to_string())
}

fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    [cookie_token(headers), bearer(headers)].into_iter().flatten().any(|t| eq_ct(t.as_bytes(), state.token.as_bytes()))
}

async fn check_host(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if let Some(allowed) = &state.allowed_hosts {
        let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
        if !allowed.iter().any(|a| a.eq_ignore_ascii_case(host)) {
            return (StatusCode::FORBIDDEN, "허용되지 않은 Host 입니다").into_response();
        }
    }
    next.run(req).await
}

async fn require_auth(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if !authorized(&state, req.headers()) {
        return ApiError::new(StatusCode::UNAUTHORIZED, "토큰이 필요합니다. kkotge serve 가 출력한 주소로 여세요")
            .into_response();
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let h = req.headers();
        if h.get(CSRF_HEADER).and_then(|v| v.to_str().ok()) != Some("1") {
            return ApiError::new(StatusCode::FORBIDDEN, "X-Kkotge 헤더가 없습니다").into_response();
        }
        if let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            let same = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")) == Some(host);
            if !same {
                return ApiError::new(StatusCode::FORBIDDEN, "다른 출처의 요청입니다").into_response();
            }
        }
    }
    next.run(req).await
}

#[derive(Deserialize)]
struct IndexQuery {
    token: Option<String>,
}

async fn index(State(state): State<Arc<AppState>>, Query(q): Query<IndexQuery>, headers: HeaderMap) -> Response {
    if let Some(t) = q.token {
        if !eq_ct(t.as_bytes(), state.token.as_bytes()) {
            return (StatusCode::UNAUTHORIZED, Html(UNAUTHORIZED_HTML)).into_response();
        }
        // 토큰을 쿠키로 옮기고 주소창·기록에서 지운다.
        let cookie = format!("{COOKIE}={}; HttpOnly; SameSite=Strict; Path=/", state.token);
        let mut resp = Redirect::to("/").into_response();
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().insert(header::SET_COOKIE, v);
        }
        return resp;
    }
    if !authorized(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, Html(UNAUTHORIZED_HTML)).into_response();
    }
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::HeaderName::from_static("x-frame-options"), "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; frame-ancestors 'none'",
            ),
        ],
        Html(INDEX_HTML),
    )
        .into_response()
}

const UNAUTHORIZED_HTML: &str = "<!doctype html><meta charset=utf-8><title>kkotge</title>\
<p style=\"font-family:sans-serif;margin:3rem\">🦀 토큰이 필요합니다. 터미널에서 <code>kkotge serve</code> 가 출력한 주소(<code>?token=…</code>)로 여세요.</p>";

async fn info(State(state): State<Arc<AppState>>) -> Json<Value> {
    let tools: Vec<Value> = state
        .agent
        .tools
        .specs()
        .iter()
        .map(|s| json!({"name": s.name, "description": s.description.lines().next().unwrap_or("")}))
        .collect();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "provider": state.provider,
        "model": state.model,
        "cwd": state.cwd.display().to_string(),
        "approval_mode": format!("{:?}", state.runtime.cfg.approvals.mode).to_lowercase(),
        "tools": tools,
    }))
}

async fn skills(State(state): State<Arc<AppState>>) -> Json<Value> {
    if !state.runtime.cfg.tools.enabled.iter().any(|t| t == "skills") {
        return Json(json!([]));
    }
    let all = kkotge_tools::skills::discover(&state.runtime.home, &state.cwd, &state.runtime.cfg.skills);
    Json(Value::Array(all.iter().map(|s| json!({"name": s.name, "description": s.description})).collect()))
}

async fn list_sessions(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let Some(store) = state.runtime.store.clone() else { return Ok(Json(json!([]))) };
    let list = tokio::task::spawn_blocking(move || store.list(100))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let running: Vec<String> =
        state.live_map().iter().filter(|(_, l)| l.is_running()).map(|(id, _)| id.clone()).collect();
    Ok(Json(Value::Array(
        list.iter()
            .map(|m| {
                let mut v = wire::session_meta(m);
                v["running"] = json!(running.contains(&m.id));
                v
            })
            .collect(),
    )))
}

async fn create_session(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let session = state
        .runtime
        .new_session(&state.agent, state.cwd.clone())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let live = state.attach(session)?;
    Ok(Json(json!({"id": live.id})))
}

async fn get_session(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let live = state.get_live(&id).await?;
    let (messages, usage) = match live.try_messages() {
        Some(m) => m,
        // 턴 실행 중: 저장소에는 단계마다 기록되므로 거기서 읽는다.
        None => {
            let store = state.runtime.store.clone().ok_or_else(|| ApiError::internal("저장소가 없습니다"))?;
            let id2 = id.clone();
            let s = tokio::task::spawn_blocking(move || store.load(&id2))
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(|e| ApiError::internal(e.to_string()))?;
            (s.messages, s.meta.usage)
        }
    };
    Ok(Json(json!({
        "id": id,
        "running": live.is_running(),
        "messages": wire::messages(&messages),
        "usage": wire::usage(&usage),
        "pending_approvals": live.approver.pending_events(),
    })))
}

#[derive(Deserialize)]
struct SendBody {
    text: String,
}

async fn send_message(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<SendBody>,
) -> ApiResult<StatusCode> {
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::bad_request("빈 메시지입니다"));
    }
    let live = state.get_live(&id).await?;
    let text = expand_skill(&state, text)?;
    live.start_turn(state.agent.clone(), text)
        .map_err(|_| ApiError::new(StatusCode::CONFLICT, "이 세션은 이미 응답 중입니다"))?;
    Ok(StatusCode::ACCEPTED)
}

/// `/<스킬> 요청` 이면 스킬 본문을 담은 메시지로 바꾼다. 스킬이 아니면 그대로.
fn expand_skill(state: &AppState, text: String) -> ApiResult<String> {
    let Some(cmd) = text.strip_prefix('/') else { return Ok(text) };
    if !state.runtime.cfg.tools.enabled.iter().any(|t| t == "skills") {
        return Ok(text);
    }
    let (name, rest) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
    match kkotge_tools::skills::find(&state.runtime.home, &state.cwd, &state.runtime.cfg.skills, name) {
        Some(skill) => kkotge_tools::skills::invocation_message(&skill, rest)
            .map_err(|e| ApiError::internal(format!("스킬을 읽을 수 없습니다: {e}"))),
        None => Ok(text),
    }
}

async fn cancel(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let live = state.get_live(&id).await?;
    Ok(Json(json!({"cancelled": live.cancel()})))
}

#[derive(Deserialize)]
struct ApproveBody {
    decision: String,
}

async fn approve(
    State(state): State<Arc<AppState>>,
    Path((id, aid)): Path<(String, u64)>,
    Json(body): Json<ApproveBody>,
) -> ApiResult<Json<Value>> {
    let decision = match body.decision.as_str() {
        "once" => Decision::Once,
        "session" => Decision::Session,
        "deny" => Decision::Deny,
        other => return Err(ApiError::bad_request(format!("decision 은 once|session|deny: {other}"))),
    };
    let live = state.get_live(&id).await?;
    if !live.approver.resolve(aid, decision) {
        return Err(ApiError::not_found("이미 처리했거나 없는 승인 요청입니다"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn events(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let live = state.get_live(&id).await?;
    // 구독을 먼저 해야 hello 와 이후 이벤트 사이에 빠지는 것이 없다.
    let rx = live.tx.subscribe();
    let mut initial = vec![json!({"type": "hello", "running": live.is_running()})];
    initial.extend(live.approver.pending_events());
    let rest = futures::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Ok(v) => Some((v, rx)),
            Err(broadcast::error::RecvError::Lagged(n)) => Some((json!({"type": "lagged", "missed": n}), rx)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    let stream = futures::stream::iter(initial).chain(rest).map(|v| Ok(Event::default().data(v.to_string())));
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}
