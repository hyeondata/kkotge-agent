//! 게이트웨이: 모의 텔레그램 Bot API·모의 슬랙(Socket Mode 웹소켓)으로 허용 목록, 대화, 채팅 승인, 중단, 명령을 검증한다.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::{Message as Ws, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use kkotge_agent::{Agent, AgentSettings, Runtime};
use kkotge_config::{ApiKind, CompressionConfig, Config, Home, Secrets, UserIds};
use kkotge_core::{Message, ToolCall, Usage};
use kkotge_gateway::Gateway;
use kkotge_gateway::slack::Slack;
use kkotge_gateway::telegram::Telegram;
use kkotge_providers::{DeltaSink, ModelRequest, ModelResponse, Provider, ProviderError, StopReason};
use kkotge_store::Store;
use kkotge_tools::{ApprovalRequest, Approver, Decision, ToolRegistry};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

// ---------- 가짜 모델 ----------

type Step = Box<dyn Fn() -> Message + Send + Sync>;
struct Scripted(Mutex<VecDeque<Step>>);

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
        _: ModelRequest<'_>,
        _: DeltaSink<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ProviderError> {
        let step = self.0.lock().unwrap().pop_front();
        let Some(step) = step else {
            // 스크립트가 끝나면 중단될 때까지 기다린다.
            cancel.cancelled().await;
            return Err(ProviderError::Cancelled);
        };
        let message = step();
        let stop = if message.tool_calls().is_empty() { StopReason::EndTurn } else { StopReason::ToolUse };
        Ok(ModelResponse { message, stop, usage: Usage::default(), model: "m".into() })
    }
}

fn terminal(cmd: &str) -> Message {
    Message::Assistant {
        content: None,
        tool_calls: vec![ToolCall {
            id: "t1".into(),
            name: "terminal".into(),
            arguments: json!({"command": cmd}).to_string(),
        }],
        reasoning: None,
        provider_raw: None,
    }
}

struct NeverAsked;
#[async_trait]
impl Approver for NeverAsked {
    async fn ask(&self, _: &ApprovalRequest) -> Decision {
        panic!("게이트웨이 세션은 채팅 승인자를 써야 한다")
    }
}

fn gateway(dir: &std::path::Path, steps: Vec<Step>) -> (Gateway, Arc<Runtime>, std::path::PathBuf) {
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut cfg = Config::default();
    cfg.tools.enabled = vec!["files".into(), "terminal".into()];
    let runtime = Arc::new(Runtime {
        cfg,
        home: Home::new(dir.join("home")),
        secrets: Secrets::from_map(Default::default()),
        store: Some(Store::open_in_memory().unwrap()),
        approver: Arc::new(NeverAsked),
        mcp: Arc::default(),
    });
    let agent = Arc::new(Agent {
        provider: Arc::new(Scripted(Mutex::new(steps.into()))),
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
    });
    (Gateway::new(runtime.clone(), agent, "scripted", "m", cwd.clone()), runtime, cwd)
}

async fn eventually<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..200 {
        if let Some(v) = f() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("시간 안에 일어나지 않음: {what}");
}

// ---------- 모의 텔레그램 ----------

#[derive(Default)]
struct Tg {
    updates: Mutex<VecDeque<Value>>,
    notify: Notify,
    calls: Mutex<Vec<(String, Value)>>,
    next_id: Mutex<i64>,
}

impl Tg {
    fn push(&self, from: i64, text: &str) {
        let mut id = self.next_id.lock().unwrap();
        *id += 1;
        self.updates.lock().unwrap().push_back(json!({
            "update_id": *id,
            "message": {"message_id": *id, "from": {"id": from, "first_name": "t"}, "chat": {"id": from, "type": "private"}, "text": text}
        }));
        self.notify.notify_one();
    }
    fn texts(&self, method: &str) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, b)| b["text"].as_str().unwrap_or("").to_string())
            .collect()
    }
}

async fn tg_api(
    State(tg): State<Arc<Tg>>,
    Path((bot, method)): Path<(String, String)>,
    body: String,
) -> axum::Json<Value> {
    assert_eq!(bot, "botTEST:TOKEN");
    let body: Value = serde_json::from_str(&body).unwrap_or(json!({}));
    let result = match method.as_str() {
        "getMe" => json!({"id": 7, "username": "kkotge_bot"}),
        "getUpdates" => {
            if tg.updates.lock().unwrap().is_empty() {
                let _ = tokio::time::timeout(Duration::from_millis(300), tg.notify.notified()).await;
            }
            let ups: Vec<Value> = tg.updates.lock().unwrap().drain(..).collect();
            json!(ups)
        }
        "sendMessage" => {
            tg.calls.lock().unwrap().push((method.clone(), body));
            let n = tg.calls.lock().unwrap().len();
            json!({"message_id": 1000 + n})
        }
        _ => {
            tg.calls.lock().unwrap().push((method.clone(), body));
            json!(true)
        }
    };
    axum::Json(json!({"ok": true, "result": result}))
}

async fn start_tg() -> (Arc<Tg>, String) {
    let tg = Arc::new(Tg::default());
    let app = Router::new().route("/{bot}/{method}", post(tg_api)).with_state(tg.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (tg, format!("http://{addr}"))
}

#[tokio::test]
async fn telegram_conversation_with_chat_approval() {
    let dir = tempfile::tempdir().unwrap();
    let (mut gw, runtime, cwd) = gateway(
        dir.path(),
        vec![Box::new(|| terminal("rm -r build")), Box::new(|| Message::assistant_text("build 를 지웠습니다"))],
    );
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let (tg, base) = start_tg().await;
    let platform = Telegram::new(&base, "TEST:TOKEN", true).unwrap().with_poll_timeout(1);
    gw.add_platform(Arc::new(platform), UserIds(vec!["42".into()]));
    let cancel = CancellationToken::new();
    let run = tokio::spawn(Arc::new(gw).run(cancel.clone()));

    // 허용되지 않은 사용자: 거부하고 ID 를 알려 준다
    tg.push(99, "안녕");
    let denied =
        eventually("거부 응답", || tg.texts("sendMessage").into_iter().find(|t| t.contains("권한이 없습니다"))).await;
    assert!(denied.contains("99"));

    // 허용된 사용자: 위험한 명령은 채팅으로 묻는다
    tg.push(42, "build 지워줘");
    let prompt =
        eventually("승인 요청", || tg.texts("sendMessage").into_iter().find(|t| t.starts_with("⚠ 승인 필요"))).await;
    assert!(prompt.contains("rm -r build") && prompt.contains("yes"));
    assert!(cwd.join("build").exists());
    // 답을 기다리는 동안 새 메시지는 받지 않는다
    tg.push(42, "다른 질문");
    eventually("응답 중 안내", || tg.texts("sendMessage").into_iter().find(|t| t.contains("아직 응답 중"))).await;

    tg.push(42, "yes");
    eventually("최종 답", || tg.texts("sendMessage").into_iter().find(|t| t == "build 를 지웠습니다")).await;
    assert!(!cwd.join("build").exists());
    // 진행 상황 메시지는 끝나면 요약으로 바뀐다
    eventually("진행 요약", || {
        let all = [tg.texts("editMessageText"), tg.texts("sendMessage")].concat();
        all.into_iter().find(|t| t == "✓ 도구 1회 실행")
    })
    .await;
    assert!(tg.texts("sendMessage").iter().any(|t| t.starts_with("⏳ 작업 중…\n⏺ terminal")));

    // 세션 매핑이 파일로 남고, /new 는 새 세션으로 바꾼다
    let map_path = runtime.home.gateway_dir().join("sessions.json");
    let first: Value = serde_json::from_str(&std::fs::read_to_string(&map_path).unwrap()).unwrap();
    let first_id = first["telegram:42"].as_str().unwrap().to_string();
    tg.push(42, "/new");
    eventually("새 대화", || tg.texts("sendMessage").into_iter().find(|t| t == "새 대화를 시작했습니다")).await;
    let second: Value = serde_json::from_str(&std::fs::read_to_string(&map_path).unwrap()).unwrap();
    assert_ne!(second["telegram:42"].as_str().unwrap(), first_id);
    // 대화는 저장소에 남아 터미널·웹에서도 볼 수 있다
    let stored = runtime.store.as_ref().unwrap().load(&first_id).unwrap();
    assert_eq!(stored.messages.len(), 4);

    tg.push(42, "/status");
    eventually("상태", || tg.texts("sendMessage").into_iter().find(|t| t.starts_with("모델 scripted:m"))).await;
    tg.push(42, "/no");
    eventually("승인 없음 안내", || {
        tg.texts("sendMessage").into_iter().find(|t| t == "기다리는 승인 요청이 없습니다")
    })
    .await;

    cancel.cancel();
    run.await.unwrap().unwrap();
}

#[tokio::test]
async fn telegram_stop_denies_pending_approval() {
    let dir = tempfile::tempdir().unwrap();
    let (mut gw, _rt, cwd) = gateway(dir.path(), vec![Box::new(|| terminal("rm -r build"))]);
    std::fs::create_dir_all(cwd.join("build")).unwrap();
    let (tg, base) = start_tg().await;
    gw.add_platform(
        Arc::new(Telegram::new(&base, "TEST:TOKEN", true).unwrap().with_poll_timeout(1)),
        UserIds(vec!["42".into()]),
    );
    let cancel = CancellationToken::new();
    let run = tokio::spawn(Arc::new(gw).run(cancel.clone()));

    tg.push(42, "지워");
    eventually("승인 요청", || tg.texts("sendMessage").into_iter().find(|t| t.starts_with("⚠ 승인 필요"))).await;
    tg.push(42, "/stop");
    eventually("중단 결과", || tg.texts("sendMessage").into_iter().find(|t| t.contains("⏹ 중단했습니다"))).await;
    assert!(cwd.join("build").exists(), "거부된 명령은 실행되지 않는다");

    cancel.cancel();
    run.await.unwrap().unwrap();
}

// ---------- 모의 슬랙 ----------

#[derive(Default)]
struct Sl {
    calls: Mutex<Vec<(String, Value, String)>>,
    acks: Mutex<Vec<String>>,
    envelopes: Mutex<Option<mpsc::UnboundedReceiver<Value>>>,
    ws_url: Mutex<String>,
}

async fn sl_api(
    State(sl): State<Arc<Sl>>,
    Path(method): Path<String>,
    headers: axum::http::HeaderMap,
    body: String,
) -> axum::Json<Value> {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let body: Value = serde_json::from_str(&body).unwrap_or(json!({}));
    let r = match method.as_str() {
        "apps.connections.open" => {
            assert_eq!(auth, "Bearer xapp-test");
            json!({"ok": true, "url": *sl.ws_url.lock().unwrap()})
        }
        "auth.test" => json!({"ok": true, "user_id": "UBOT"}),
        _ => {
            assert_eq!(auth, "Bearer xoxb-test");
            json!({"ok": true, "ts": format!("9.{}", sl.calls.lock().unwrap().len())})
        }
    };
    sl.calls.lock().unwrap().push((method, body, auth));
    axum::Json(r)
}

async fn sl_ws(State(sl): State<Arc<Sl>>, ws: WebSocketUpgrade) -> axum::response::Response {
    ws.on_upgrade(move |mut socket| async move {
        let mut rx = sl.envelopes.lock().unwrap().take().expect("연결은 한 번");
        socket.send(Ws::Text(json!({"type": "hello"}).to_string().into())).await.unwrap();
        loop {
            tokio::select! {
                env = rx.recv() => match env {
                    Some(e) => socket.send(Ws::Text(e.to_string().into())).await.unwrap(),
                    None => break,
                },
                msg = socket.recv() => match msg {
                    Some(Ok(Ws::Text(t))) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        sl.acks.lock().unwrap().push(v["envelope_id"].as_str().unwrap().to_string());
                    }
                    Some(Ok(_)) => {}
                    _ => break,
                },
            }
        }
    })
}

#[tokio::test]
async fn slack_socket_mode_dm_and_mention() {
    let dir = tempfile::tempdir().unwrap();
    let (mut gw, _rt, _cwd) = gateway(
        dir.path(),
        vec![Box::new(|| Message::assistant_text("안녕하세요")), Box::new(|| Message::assistant_text("스레드 답"))],
    );
    let sl = Arc::new(Sl::default());
    let (etx, erx) = mpsc::unbounded_channel();
    *sl.envelopes.lock().unwrap() = Some(erx);
    let app = Router::new().route("/api/{method}", post(sl_api)).route("/ws", get(sl_ws)).with_state(sl.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    *sl.ws_url.lock().unwrap() = format!("ws://{addr}/ws");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    assert!(Slack::new(&format!("http://{addr}/api"), "bad", "xapp-test").is_err());
    let slack = Slack::new(&format!("http://{addr}/api"), "xoxb-test", "xapp-test").unwrap();
    gw.add_platform(Arc::new(slack), UserIds(vec!["U1".into()]));
    let cancel = CancellationToken::new();
    let run = tokio::spawn(Arc::new(gw).run(cancel.clone()));

    let posts = |sl: &Sl| -> Vec<Value> {
        sl.calls.lock().unwrap().iter().filter(|(m, ..)| m == "chat.postMessage").map(|(_, b, _)| b.clone()).collect()
    };

    etx.send(json!({"envelope_id": "e1", "type": "events_api", "payload": {"event":
        {"type": "message", "channel_type": "im", "channel": "D1", "user": "U1", "text": "안녕", "ts": "1.0"}}}))
        .unwrap();
    let reply = eventually("DM 답", || posts(&sl).into_iter().find(|b| b["text"] == "안녕하세요")).await;
    assert_eq!(reply["channel"], "D1");
    assert!(reply.get("thread_ts").is_none());
    assert!(sl.acks.lock().unwrap().contains(&"e1".to_string()));

    // 채널 멘션은 그 메시지의 스레드에 답한다
    etx.send(json!({"envelope_id": "e2", "type": "events_api", "payload": {"event":
        {"type": "app_mention", "channel": "C1", "user": "U1", "text": "<@UBOT> 요약해줘", "ts": "5.5"}}}))
        .unwrap();
    let reply = eventually("스레드 답", || posts(&sl).into_iter().find(|b| b["text"] == "스레드 답")).await;
    assert_eq!((reply["channel"].as_str(), reply["thread_ts"].as_str()), (Some("C1"), Some("5.5")));

    // 허용되지 않은 사용자
    etx.send(json!({"envelope_id": "e3", "type": "events_api", "payload": {"event":
        {"type": "message", "channel_type": "im", "channel": "D2", "user": "U9", "text": "hi", "ts": "6.0"}}}))
        .unwrap();
    let denied = eventually("거부", || {
        posts(&sl).into_iter().find(|b| b["text"].as_str().unwrap_or("").contains("권한이 없습니다"))
    })
    .await;
    assert!(denied["text"].as_str().unwrap().contains("U9"));
    eventually("ack 3개", || (sl.acks.lock().unwrap().len() == 3).then_some(())).await;

    cancel.cancel();
    run.await.unwrap().unwrap();
}
