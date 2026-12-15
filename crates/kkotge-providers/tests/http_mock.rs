//! 로컬 모의 서버를 상대로 실제 HTTP + SSE 경로를 검증한다.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use kkotge_config::{Config, Secrets};
use kkotge_core::Message;
use kkotge_providers::{ModelRequest, ProviderError, StopReason, StreamDelta, build_provider};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

type Seen = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("event: {}\ndata: {}\n\n", e["type"].as_str().unwrap_or(""), e)).collect()
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

fn config(provider: &str, base_url: &str) -> Config {
    toml::from_str(&format!("[model]\nprovider = \"{provider}\"\n[providers.{provider}]\nbase_url = \"{base_url}\"\n"))
        .unwrap()
}

fn secrets(pairs: &[(&str, &str)]) -> Secrets {
    Secrets::from_map(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
}

#[tokio::test]
async fn anthropic_stream_end_to_end() {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let router = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, body: String| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push((headers, serde_json::from_str(&body).unwrap()));
                let body = sse(&[
                    json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 3, "output_tokens": 1}}}),
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "안녕"}}),
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "하세요"}}),
                    json!({"type": "content_block_stop", "index": 0}),
                    json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
                    json!({"type": "message_stop"}),
                ]);
                Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
            }
        }),
    );
    let base = serve(router).await;
    let cfg = config("anthropic", &base);
    let provider = build_provider(
        cfg.provider("anthropic").unwrap(),
        secrets(&[("ANTHROPIC_API_KEY", "sk-test-key")]),
        Duration::from_secs(5),
    )
    .unwrap();

    let messages = vec![Message::user("hi")];
    let deltas = Mutex::new(String::new());
    let sink = |d: StreamDelta| {
        if let StreamDelta::Text(t) = d {
            deltas.lock().unwrap().push_str(&t);
        }
    };
    let req = ModelRequest {
        model: "claude-opus-5-5",
        system: "sys",
        messages: &messages,
        tools: &[],
        max_tokens: None,
        history_rewritten: false,
    };
    let resp = provider.complete(req, &sink, &CancellationToken::new()).await.unwrap();
    assert_eq!(resp.stop, StopReason::EndTurn);
    assert_eq!(resp.message.text(), "안녕하세요");
    assert_eq!(*deltas.lock().unwrap(), "안녕하세요");
    assert_eq!(resp.usage.output_tokens, 4);

    let (headers, body) = seen.lock().unwrap()[0].clone();
    assert_eq!(headers["x-api-key"], "sk-test-key");
    assert_eq!(headers["anthropic-version"], "2026-10-21");
    assert_eq!(headers["anthropic-beta"], "server-side-fallback-2026-07-01");
    assert_eq!(body["model"], "claude-opus-5-5");
    assert_eq!(body["stream"], true);
}

#[tokio::test]
async fn chat_completions_stream_and_bearer_auth() {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: String| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push((headers, serde_json::from_str(&body).unwrap()));
                let chunks = [
                    json!({"choices": [{"delta": {"content": "ok"}}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
                ];
                let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
                body.push_str("data: [DONE]\n\n");
                Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
            }
        }),
    );
    let base = serve(router).await;
    let cfg = config("openrouter", &format!("{base}/v1"));
    let provider = build_provider(
        cfg.provider("openrouter").unwrap(),
        secrets(&[("OPENROUTER_API_KEY", "or-key")]),
        Duration::from_secs(5),
    )
    .unwrap();
    let messages = vec![Message::user("hi")];
    let req = ModelRequest {
        model: "m",
        system: "",
        messages: &messages,
        tools: &[],
        max_tokens: None,
        history_rewritten: false,
    };
    let resp = provider.complete(req, &|_| {}, &CancellationToken::new()).await.unwrap();
    assert_eq!(resp.message.text(), "ok");
    assert_eq!(seen.lock().unwrap()[0].0["authorization"], "Bearer or-key");
}

#[tokio::test]
async fn http_errors_carry_status_message_and_retry_after() {
    let router = Router::new().route(
        "/v1/messages",
        post(|| async {
            Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", "7")
                .body(Body::from(r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#))
                .unwrap()
        }),
    );
    let base = serve(router).await;
    let cfg = config("anthropic", &base);
    let provider = build_provider(
        cfg.provider("anthropic").unwrap(),
        secrets(&[("ANTHROPIC_API_KEY", "k")]),
        Duration::from_secs(5),
    )
    .unwrap();
    let messages = vec![Message::user("hi")];
    let req = ModelRequest {
        model: "m",
        system: "",
        messages: &messages,
        tools: &[],
        max_tokens: None,
        history_rewritten: false,
    };
    let err = provider.complete(req, &|_| {}, &CancellationToken::new()).await.unwrap_err();
    assert_eq!(
        err,
        ProviderError::Http { status: 429, message: "rate_limit_error: slow down".into(), retry_after: Some(7) }
    );
    assert!(err.is_retryable());
}

#[tokio::test]
async fn missing_key_is_reported_before_any_request() {
    let cfg = config("anthropic", "http://127.0.0.1:9");
    let provider =
        build_provider(cfg.provider("anthropic").unwrap(), Secrets::default(), Duration::from_secs(5)).unwrap();
    // 이 테스트는 프로세스 환경에 ANTHROPIC_API_KEY 가 없을 때만 의미가 있다.
    if std::env::var("ANTHROPIC_API_KEY").is_ok() || std::env::var("ANTHROPIC_AUTH_TOKEN").is_ok() {
        return;
    }
    let messages = vec![Message::user("hi")];
    let req = ModelRequest {
        model: "m",
        system: "",
        messages: &messages,
        tools: &[],
        max_tokens: None,
        history_rewritten: false,
    };
    let err = provider.complete(req, &|_| {}, &CancellationToken::new()).await.unwrap_err();
    assert!(matches!(err, ProviderError::Auth(_)), "{err:?}");
}

#[tokio::test]
async fn cancellation_stops_a_stalled_stream() {
    let router = Router::new().route(
        "/v1/messages",
        post(|| async {
            let stream = futures::stream::pending::<Result<Vec<u8>, std::io::Error>>();
            Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(stream)).unwrap()
        }),
    );
    let base = serve(router).await;
    let cfg = config("anthropic", &base);
    let provider = build_provider(
        cfg.provider("anthropic").unwrap(),
        secrets(&[("ANTHROPIC_API_KEY", "k")]),
        Duration::from_secs(60),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        c.cancel();
    });
    let messages = vec![Message::user("hi")];
    let req = ModelRequest {
        model: "m",
        system: "",
        messages: &messages,
        tools: &[],
        max_tokens: None,
        history_rewritten: false,
    };
    let started = std::time::Instant::now();
    let err = provider.complete(req, &|_| {}, &cancel).await.unwrap_err();
    assert_eq!(err, ProviderError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
}

fn fake_jwt(claims: Value) -> String {
    use base64::Engine;
    let enc = |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    format!("{}.{}.sig", enc(&json!({"alg": "none"})), enc(&claims))
}

/// Codex: 401 이면 토큰을 한 번 갱신해 다시 보내고, 이름(originator)과 계정 헤더를 보낸다.
#[tokio::test]
async fn codex_refreshes_on_401_and_identifies_itself() {
    use kkotge_providers::Provider;
    use kkotge_providers::codex::CodexProvider;
    use kkotge_providers::codex_auth::{CodexAuth, Tokens};

    let far = 4_000_000_000u64;
    let old = fake_jwt(json!({"exp": far, "n": 1, "https://api.openai.com/auth": {"chatgpt_account_id": "acc-9"}}));
    let new = fake_jwt(json!({"exp": far, "n": 2, "https://api.openai.com/auth": {"chatgpt_account_id": "acc-9"}}));
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let (old_c, new_c) = (old.clone(), new.clone());
    let router = Router::new()
        .route(
            "/codex/responses",
            post(move |headers: HeaderMap, body: String| {
                let (s, old) = (s.clone(), old_c.clone());
                async move {
                    let stale = headers["authorization"] == format!("Bearer {old}").as_str();
                    s.lock().unwrap().push((headers, serde_json::from_str(&body).unwrap()));
                    if stale {
                        return Response::builder().status(401).body(Body::from("{\"detail\":\"expired\"}")).unwrap();
                    }
                    let body = sse(&[
                        json!({"type": "response.output_text.delta", "delta": "안녕"}),
                        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "안녕"}]}}),
                        json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 5, "output_tokens": 1}}}),
                    ]);
                    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
                }
            }),
        )
        .route(
            "/oauth/token",
            post(move || {
                let new = new_c.clone();
                async move {
                    Response::builder()
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"access_token": new, "refresh_token": "r2"}).to_string()))
                        .unwrap()
                }
            }),
        );
    let base = serve(router).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("codex.json");
    CodexAuth::save(&path, &Tokens { access_token: old.clone(), refresh_token: "r1".into() }).unwrap();
    let auth = Arc::new(CodexAuth::with_token_url(&path, format!("{base}/oauth/token")));
    let mut pcfg = kkotge_config::builtin_providers().remove("codex").unwrap();
    pcfg.base_url = format!("{base}/codex");
    let provider =
        CodexProvider::new(pcfg, auth, kkotge_providers::http::HttpClient::new(Duration::from_secs(5)).unwrap());

    let messages = vec![Message::user("hi")];
    let req = ModelRequest {
        model: "gpt-x",
        system: "s",
        messages: &messages,
        tools: &[],
        max_tokens: None,
        history_rewritten: false,
    };
    let resp = provider.complete(req, &|_| {}, &CancellationToken::new()).await.unwrap();
    assert_eq!(resp.stop, StopReason::EndTurn);
    assert_eq!(resp.message.text(), "안녕");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "401 뒤 한 번만 다시 보낸다");
    let h = &seen[1].0;
    assert_eq!(h["authorization"], format!("Bearer {new}").as_str());
    assert_eq!(h["originator"], "kkotge-agent");
    assert!(h["user-agent"].to_str().unwrap().starts_with("kkotge-agent/"));
    assert_eq!(h["chatgpt-account-id"], "acc-9");
    assert_eq!(CodexAuth::load(&path).unwrap().refresh_token, "r2");
}
