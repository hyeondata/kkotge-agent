//! 텔레그램: Bot API 롱 폴링 (`getUpdates`). 공개 주소·웹훅이 필요 없다.
//!
//! 토큰은 URL 경로에 들어가므로 오류 메시지에서 URL 을 지운다 (`without_url`).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{OnceCell, mpsc};
use tokio_util::sync::CancellationToken;

use crate::{ChatRef, Incoming, Platform};

pub struct Telegram {
    http: reqwest::Client,
    base: String,
    require_mention: bool,
    poll_timeout_secs: u64,
    me: OnceCell<(i64, String)>,
}

impl Telegram {
    pub fn new(api_base: &str, token: &str, require_mention_in_groups: bool) -> anyhow::Result<Self> {
        anyhow::ensure!(!token.trim().is_empty(), "TELEGRAM_BOT_TOKEN 이 비어 있습니다");
        Ok(Self {
            http: reqwest::Client::builder().build().context("HTTP 클라이언트")?,
            base: format!("{}/bot{}", api_base.trim_end_matches('/'), token.trim()),
            require_mention: require_mention_in_groups,
            poll_timeout_secs: 25,
            me: OnceCell::new(),
        })
    }

    /// 테스트용: 롱 폴링 대기 시간.
    pub fn with_poll_timeout(mut self, secs: u64) -> Self {
        self.poll_timeout_secs = secs;
        self
    }

    async fn call(&self, method: &str, body: Value, timeout: Duration) -> anyhow::Result<Value> {
        let resp = self
            .http
            .post(format!("{}/{method}", self.base))
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("텔레그램 {method} 요청 실패: {}", e.without_url()))?;
        let status = resp.status();
        let v: Value = resp
            .json()
            .await
            .map_err(|e| anyhow!("텔레그램 {method} 응답을 읽지 못함 ({status}): {}", e.without_url()))?;
        if v["ok"] != json!(true) {
            bail!("텔레그램 {method} 실패 ({status}): {}", v["description"].as_str().unwrap_or("알 수 없는 오류"));
        }
        Ok(v["result"].clone())
    }

    async fn me(&self) -> anyhow::Result<&(i64, String)> {
        self.me
            .get_or_try_init(|| async {
                let me = self.call("getMe", json!({}), Duration::from_secs(30)).await?;
                Ok::<_, anyhow::Error>((
                    me["id"].as_i64().unwrap_or(0),
                    me["username"].as_str().unwrap_or("").to_string(),
                ))
            })
            .await
    }

    /// 업데이트 하나를 받은 메시지로. 처리할 것이 아니면 None.
    pub fn parse_update(&self, u: &Value, bot_id: i64, bot_username: &str) -> Option<Incoming> {
        let m = u.get("message")?;
        let text = m["text"].as_str()?;
        let from = &m["from"];
        if from["is_bot"].as_bool().unwrap_or(false) {
            return None;
        }
        let chat_type = m["chat"]["type"].as_str().unwrap_or("private");
        let mention = format!("@{bot_username}");
        let mut text = text.to_string();
        if chat_type != "private" {
            let mentioned = !bot_username.is_empty() && text.to_lowercase().contains(&mention.to_lowercase());
            let reply_to_bot = m["reply_to_message"]["from"]["id"].as_i64() == Some(bot_id);
            let command = text.starts_with('/');
            if self.require_mention && !(mentioned || reply_to_bot || command) {
                return None;
            }
            if mentioned {
                // 대소문자 무시로 멘션을 지운다.
                let lower = text.to_lowercase();
                if let Some(i) = lower.find(&mention.to_lowercase()) {
                    text.replace_range(i..i + mention.len(), "");
                }
            }
        }
        let user_label = from["username"]
            .as_str()
            .map(|u| format!("@{u}"))
            .or_else(|| from["first_name"].as_str().map(String::from))
            .unwrap_or_default();
        Some(Incoming {
            platform: "telegram",
            chat: ChatRef {
                id: m["chat"]["id"].as_i64()?.to_string(),
                thread: m["message_thread_id"].as_i64().map(|t| t.to_string()),
            },
            user: from["id"].as_i64()?.to_string(),
            user_label,
            text: text.trim().to_string(),
        })
    }

    fn target(chat: &ChatRef) -> Value {
        let mut v = json!({"chat_id": chat.id.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(chat.id.clone()))});
        if let Some(t) = chat.thread.as_ref().and_then(|t| t.parse::<i64>().ok()) {
            v["message_thread_id"] = json!(t);
        }
        v
    }
}

#[async_trait]
impl Platform for Telegram {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn max_message_chars(&self) -> usize {
        4000
    }
    async fn send(&self, chat: &ChatRef, text: &str) -> anyhow::Result<Option<String>> {
        let mut body = Self::target(chat);
        body["text"] = json!(text);
        body["link_preview_options"] = json!({"is_disabled": true});
        let r = self.call("sendMessage", body, Duration::from_secs(30)).await?;
        Ok(r["message_id"].as_i64().map(|i| i.to_string()))
    }
    async fn edit(&self, chat: &ChatRef, message_id: &str, text: &str) -> anyhow::Result<()> {
        let mut body = Self::target(chat);
        body["message_id"] = json!(message_id.parse::<i64>().context("message_id")?);
        body["text"] = json!(text);
        match self.call("editMessageText", body, Duration::from_secs(30)).await {
            Err(e) if e.to_string().contains("message is not modified") => Ok(()),
            r => r.map(|_| ()),
        }
    }
    async fn typing(&self, chat: &ChatRef) {
        let mut body = Self::target(chat);
        body["action"] = json!("typing");
        let _ = self.call("sendChatAction", body, Duration::from_secs(10)).await;
    }
    async fn run(self: Arc<Self>, tx: mpsc::Sender<Incoming>, cancel: CancellationToken) -> anyhow::Result<()> {
        let (bot_id, username) =
            self.me().await.context("봇 정보(getMe)를 가져오지 못했습니다. 토큰을 확인하세요")?.clone();
        tracing::info!(bot = %username, "텔레그램 연결");
        let mut offset: i64 = 0;
        loop {
            let body = json!({"offset": offset, "timeout": self.poll_timeout_secs, "allowed_updates": ["message"]});
            let timeout = Duration::from_secs(self.poll_timeout_secs + 15);
            let r = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                r = self.call("getUpdates", body, timeout) => r,
            };
            let wait = match r {
                Ok(updates) => {
                    for u in updates.as_array().into_iter().flatten() {
                        if let Some(id) = u["update_id"].as_i64() {
                            offset = offset.max(id + 1);
                        }
                        if let Some(msg) = self.parse_update(u, bot_id, &username)
                            && tx.send(msg).await.is_err()
                        {
                            return Ok(());
                        }
                    }
                    continue;
                }
                // 다른 곳에서 같은 봇을 폴링하거나 웹훅이 걸려 있다.
                Err(e) if e.to_string().contains("409") => {
                    tracing::error!("{e} — 같은 봇 토큰을 쓰는 다른 프로세스나 웹훅을 멈추세요");
                    Duration::from_secs(30)
                }
                Err(e) => {
                    tracing::warn!("{e}");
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

    fn tg() -> Telegram {
        Telegram::new("http://localhost", "123:ABC", true).unwrap()
    }

    #[test]
    fn private_and_group_messages() {
        let t = tg();
        let dm = json!({"update_id": 1, "message": {"message_id": 5, "from": {"id": 42, "username": "kim"}, "chat": {"id": 42, "type": "private"}, "text": "안녕"}});
        let m = t.parse_update(&dm, 7, "kkotge_bot").unwrap();
        assert_eq!(
            (m.user.as_str(), m.chat.id.as_str(), m.text.as_str(), m.user_label.as_str()),
            ("42", "42", "안녕", "@kim")
        );

        let group = |text: &str| json!({"update_id": 2, "message": {"message_id": 6, "from": {"id": 42}, "chat": {"id": -100, "type": "supergroup"}, "message_thread_id": 9, "text": text}});
        assert!(t.parse_update(&group("그냥 잡담"), 7, "kkotge_bot").is_none());
        let m = t.parse_update(&group("@Kkotge_Bot 빌드해줘"), 7, "kkotge_bot").unwrap();
        assert_eq!(m.text, "빌드해줘");
        assert_eq!(m.chat.thread.as_deref(), Some("9"));
        assert!(t.parse_update(&group("/new@kkotge_bot"), 7, "kkotge_bot").is_some());

        let bot = json!({"update_id": 3, "message": {"from": {"id": 8, "is_bot": true}, "chat": {"id": 1, "type": "private"}, "text": "x"}});
        assert!(t.parse_update(&bot, 7, "kkotge_bot").is_none());
        let photo = json!({"update_id": 4, "message": {"from": {"id": 1}, "chat": {"id": 1, "type": "private"}}});
        assert!(t.parse_update(&photo, 7, "kkotge_bot").is_none());
    }
}
