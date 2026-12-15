//! 슬랙: Socket Mode (웹소켓). 공개 주소가 필요 없다.
//!
//! - 앱 토큰(`xapp-`, connections:write)으로 `apps.connections.open` → 웹소켓 주소.
//! - 봇 토큰(`xoxb-`)으로 `chat.postMessage` / `chat.update`.
//! - 받는 이벤트: DM(`message`, channel_type im) 과 채널 멘션(`app_mention`). 채널에서는 그 메시지의 스레드에 답하고,
//!   스레드 하나가 대화 하나다. 채널의 일반 메시지는 받지 않는다 (멘션해야 응답).
//! - 봉투(envelope)는 받는 즉시 ack 한다 (3초 안에 해야 슬랙이 다시 보내지 않는다).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{OnceCell, mpsc};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

use crate::text::strip_slack_mentions;
use crate::{ChatRef, Incoming, Platform};

pub struct Slack {
    http: reqwest::Client,
    api: String,
    bot_token: String,
    app_token: String,
    bot_user: OnceCell<String>,
}

impl Slack {
    pub fn new(api_base: &str, bot_token: &str, app_token: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(bot_token.starts_with("xoxb-"), "SLACK_BOT_TOKEN 은 xoxb- 로 시작해야 합니다");
        anyhow::ensure!(
            app_token.starts_with("xapp-"),
            "SLACK_APP_TOKEN 은 xapp- 로 시작해야 합니다 (Socket Mode 앱 토큰)"
        );
        Ok(Self {
            http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build().context("HTTP 클라이언트")?,
            api: api_base.trim_end_matches('/').to_string(),
            bot_token: bot_token.to_string(),
            app_token: app_token.to_string(),
            bot_user: OnceCell::new(),
        })
    }

    async fn call(&self, method: &str, token: &str, body: Value) -> anyhow::Result<Value> {
        let resp = self
            .http
            .post(format!("{}/{method}", self.api))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("슬랙 {method} 요청 실패: {e}"))?;
        let status = resp.status();
        let v: Value = resp.json().await.map_err(|e| anyhow!("슬랙 {method} 응답을 읽지 못함 ({status}): {e}"))?;
        if v["ok"] != json!(true) {
            bail!("슬랙 {method} 실패: {}", v["error"].as_str().unwrap_or("알 수 없는 오류"));
        }
        Ok(v)
    }

    /// 이벤트 하나를 받은 메시지로. 처리할 것이 아니면 None.
    pub fn parse_event(ev: &Value, bot_user: &str) -> Option<Incoming> {
        if ev.get("bot_id").is_some() || ev.get("subtype").is_some() {
            return None;
        }
        let user = ev["user"].as_str()?;
        if user == bot_user {
            return None;
        }
        let channel = ev["channel"].as_str()?;
        let ts = ev["ts"].as_str();
        let thread_ts = ev["thread_ts"].as_str();
        let (thread, text) = match ev["type"].as_str()? {
            "app_mention" => (thread_ts.or(ts).map(String::from), strip_slack_mentions(ev["text"].as_str()?)),
            "message" if ev["channel_type"].as_str() == Some("im") => {
                (thread_ts.map(String::from), ev["text"].as_str()?.trim().to_string())
            }
            _ => return None,
        };
        Some(Incoming {
            platform: "slack",
            chat: ChatRef { id: channel.to_string(), thread },
            user: user.to_string(),
            user_label: user.to_string(),
            text,
        })
    }

    /// 웹소켓 연결 하나를 끝날 때까지 처리한다. Ok(true) 면 다시 연결, Ok(false) 면 종료.
    async fn session(
        &self,
        tx: &mpsc::Sender<Incoming>,
        cancel: &CancellationToken,
        bot_user: &str,
    ) -> anyhow::Result<bool> {
        let open = self.call("apps.connections.open", &self.app_token, json!({})).await?;
        let url = open["url"].as_str().context("apps.connections.open 응답에 url 이 없습니다")?;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(url).await.map_err(|e| anyhow!("슬랙 웹소켓 연결 실패: {e}"))?;
        loop {
            let frame = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = ws.close(None).await;
                    return Ok(false);
                }
                f = ws.next() => f,
            };
            let Some(frame) = frame else { return Ok(true) };
            let text = match frame.map_err(|e| anyhow!("슬랙 웹소켓 오류: {e}"))? {
                WsMessage::Text(t) => t.to_string(),
                WsMessage::Ping(p) => {
                    ws.send(WsMessage::Pong(p)).await.ok();
                    continue;
                }
                WsMessage::Close(_) => return Ok(true),
                _ => continue,
            };
            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
            if let Some(id) = v["envelope_id"].as_str() {
                ws.send(WsMessage::text(json!({"envelope_id": id}).to_string()))
                    .await
                    .map_err(|e| anyhow!("슬랙 ack 실패: {e}"))?;
            }
            match v["type"].as_str() {
                Some("disconnect") => return Ok(true),
                Some("events_api") => {
                    if let Some(msg) = Self::parse_event(&v["payload"]["event"], bot_user)
                        && tx.send(msg).await.is_err()
                    {
                        return Ok(false);
                    }
                }
                _ => {}
            }
        }
    }
}

#[async_trait]
impl Platform for Slack {
    fn name(&self) -> &'static str {
        "slack"
    }
    fn max_message_chars(&self) -> usize {
        3900
    }
    async fn send(&self, chat: &ChatRef, text: &str) -> anyhow::Result<Option<String>> {
        let mut body = json!({"channel": chat.id, "text": text, "unfurl_links": false, "unfurl_media": false});
        if let Some(t) = &chat.thread {
            body["thread_ts"] = json!(t);
        }
        let r = self.call("chat.postMessage", &self.bot_token, body).await?;
        Ok(r["ts"].as_str().map(String::from))
    }
    async fn edit(&self, chat: &ChatRef, message_id: &str, text: &str) -> anyhow::Result<()> {
        self.call("chat.update", &self.bot_token, json!({"channel": chat.id, "ts": message_id, "text": text})).await?;
        Ok(())
    }
    async fn run(self: Arc<Self>, tx: mpsc::Sender<Incoming>, cancel: CancellationToken) -> anyhow::Result<()> {
        let bot_user = self
            .bot_user
            .get_or_try_init(|| async {
                let r = self.call("auth.test", &self.bot_token, json!({})).await?;
                Ok::<_, anyhow::Error>(r["user_id"].as_str().unwrap_or("").to_string())
            })
            .await
            .context("봇 정보(auth.test)를 가져오지 못했습니다. SLACK_BOT_TOKEN 을 확인하세요")?
            .clone();
        tracing::info!(bot = %bot_user, "슬랙 연결");
        loop {
            let wait = match self.session(&tx, &cancel, &bot_user).await {
                Ok(false) => return Ok(()),
                Ok(true) => Duration::from_millis(500),
                Err(e) => {
                    tracing::warn!("{e:#}");
                    Duration::from_secs(5)
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events() {
        let dm = json!({"type": "message", "channel_type": "im", "channel": "D1", "user": "U1", "text": "안녕", "ts": "1.1"});
        let m = Slack::parse_event(&dm, "UBOT").unwrap();
        assert_eq!((m.chat.id.as_str(), m.chat.thread.as_deref(), m.text.as_str()), ("D1", None, "안녕"));

        let mention =
            json!({"type": "app_mention", "channel": "C1", "user": "U1", "text": "<@UBOT> 로그 봐줘", "ts": "2.2"});
        let m = Slack::parse_event(&mention, "UBOT").unwrap();
        assert_eq!((m.chat.thread.as_deref(), m.text.as_str()), (Some("2.2"), "로그 봐줘"));
        let in_thread = json!({"type": "app_mention", "channel": "C1", "user": "U1", "text": "<@UBOT> 계속", "ts": "3.3", "thread_ts": "2.2"});
        assert_eq!(Slack::parse_event(&in_thread, "UBOT").unwrap().chat.thread.as_deref(), Some("2.2"));

        let channel_msg =
            json!({"type": "message", "channel_type": "channel", "channel": "C1", "user": "U1", "text": "잡담"});
        assert!(Slack::parse_event(&channel_msg, "UBOT").is_none());
        let bot = json!({"type": "message", "channel_type": "im", "channel": "D1", "user": "U1", "bot_id": "B1", "text": "x"});
        assert!(Slack::parse_event(&bot, "UBOT").is_none());
        let edit = json!({"type": "message", "subtype": "message_changed", "channel_type": "im", "channel": "D1"});
        assert!(Slack::parse_event(&edit, "UBOT").is_none());
        let own = json!({"type": "message", "channel_type": "im", "channel": "D1", "user": "UBOT", "text": "x"});
        assert!(Slack::parse_event(&own, "UBOT").is_none());
    }
}
