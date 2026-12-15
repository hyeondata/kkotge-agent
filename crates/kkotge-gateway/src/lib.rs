//! 메시징 게이트웨이 (`kkotge gateway`).
//!
//! 채팅 앱(텔레그램, 슬랙)의 메시지를 받아 에이전트 턴으로 돌리고 답을 보낸다.
//!
//! - 채팅 하나(텔레그램 대화·주제, 슬랙 DM·스레드) = 세션 하나. 매핑은 `~/.kkotge/gateway/sessions.json` 에 남겨
//!   재시작해도 이어간다. 세션은 REPL·웹 UI 와 같은 저장소에 있다.
//! - **허용 목록에 있는 사용자만** 쓸 수 있다. 목록이 비어 있으면 아무도 못 쓰고, 거부 응답에 그 사람의 ID 를
//!   알려 주어 관리자가 설정에 추가할 수 있게 한다.
//! - 위험한 명령은 채팅으로 묻고 `yes`/`always`/`no` 답을 기다린다 (시간 초과·중단 시 거부).
//! - 도구 실행 상황은 상태 메시지 하나를 고쳐 가며 보여 주고, 끝나면 최종 답을 보낸다.

pub mod slack;
pub mod telegram;
pub mod text;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use kkotge_agent::{Agent, Runtime, Session, TurnOutcome};
use kkotge_config::UserIds;
use kkotge_core::{AgentEvent, Message};
use kkotge_tools::{ApprovalGate, ApprovalRequest, Approver, Decision};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::text::{Answer, Command};

/// 대화 위치. `thread` 는 텔레그램 포럼 주제 또는 슬랙 스레드.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChatRef {
    pub id: String,
    pub thread: Option<String>,
}

/// 플랫폼에서 받은 메시지 하나.
#[derive(Clone, Debug)]
pub struct Incoming {
    pub platform: &'static str,
    pub chat: ChatRef,
    /// 플랫폼 사용자 ID (허용 목록과 비교).
    pub user: String,
    /// 표시용 이름.
    pub user_label: String,
    pub text: String,
}

/// 채팅 플랫폼 하나.
#[async_trait]
pub trait Platform: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    /// 메시지 하나의 최대 글자 수 (넘으면 나눠 보낸다).
    fn max_message_chars(&self) -> usize;
    /// 보낸 메시지의 ID (고치기용) 를 돌려준다.
    async fn send(&self, chat: &ChatRef, text: &str) -> anyhow::Result<Option<String>>;
    async fn edit(&self, chat: &ChatRef, message_id: &str, text: &str) -> anyhow::Result<()>;
    /// "입력 중" 표시. 지원하지 않으면 아무것도 안 한다.
    async fn typing(&self, _chat: &ChatRef) {}
    /// 메시지를 받아 `tx` 로 보낸다. `cancel` 까지 (연결이 끊기면 스스로 다시 잇는다).
    async fn run(self: Arc<Self>, tx: mpsc::Sender<Incoming>, cancel: CancellationToken) -> anyhow::Result<()>;
}

/// 채팅 → 세션 ID. 파일로 남긴다.
struct SessionMap {
    path: PathBuf,
    map: Mutex<BTreeMap<String, String>>,
}

impl SessionMap {
    fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Self { path, map: Mutex::new(map) }
    }
    fn get(&self, key: &str) -> Option<String> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned()
    }
    fn set(&self, key: &str, id: &str) {
        let snapshot = {
            let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
            m.insert(key.to_string(), id.to_string());
            serde_json::to_string_pretty(&*m).unwrap_or_default()
        };
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = self.path.with_extension("tmp");
            std::fs::write(&tmp, snapshot)?;
            std::fs::rename(&tmp, &self.path)
        };
        if let Err(e) = write() {
            tracing::warn!("게이트웨이 세션 매핑을 저장하지 못함: {e}");
        }
    }
}

/// 채팅으로 승인을 묻는다. 한 번에 하나씩 (동시에 온 요청은 차례로).
pub struct ChatApprover {
    platform: Arc<dyn Platform>,
    chat: ChatRef,
    timeout: Duration,
    turn: tokio::sync::Mutex<()>,
    slot: Mutex<Option<oneshot::Sender<Decision>>>,
}

impl ChatApprover {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<oneshot::Sender<Decision>>> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn pending(&self) -> bool {
        self.slot().is_some()
    }
    /// 대기 중인 요청에 답한다. 없으면 false.
    pub fn answer(&self, d: Decision) -> bool {
        match self.slot().take() {
            Some(tx) => tx.send(d).is_ok(),
            None => false,
        }
    }
}

#[async_trait]
impl Approver for ChatApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Decision {
        let _one_at_a_time = self.turn.lock().await;
        let (tx, rx) = oneshot::channel();
        *self.slot() = Some(tx);
        let prompt = format!(
            "⚠ 승인 필요: {}\n{}\n이유: {}\n\nyes 한 번 허용 · always 이 대화 동안 허용 · no 거부",
            req.tool, req.detail, req.reason
        );
        if let Err(e) = self.platform.send(&self.chat, &prompt).await {
            tracing::warn!("승인 요청을 보내지 못함: {e}");
            self.slot().take();
            return Decision::Deny;
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(d)) => d,
            _ => {
                if self.slot().take().is_some() {
                    let _ = self.platform.send(&self.chat, "⏱ 답이 없어 거부했습니다").await;
                }
                Decision::Deny
            }
        }
    }
}

struct Chat {
    key: String,
    platform: Arc<dyn Platform>,
    chat: ChatRef,
    session: tokio::sync::Mutex<Option<Session>>,
    running: Mutex<Option<CancellationToken>>,
    approver: Arc<ChatApprover>,
}

impl Chat {
    fn running(&self) -> std::sync::MutexGuard<'_, Option<CancellationToken>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn is_running(&self) -> bool {
        self.running().is_some()
    }
    async fn say(&self, text: &str) {
        for part in text::split_message(text, self.platform.max_message_chars()) {
            if let Err(e) = self.platform.send(&self.chat, &part).await {
                tracing::warn!(platform = self.platform.name(), "메시지를 보내지 못함: {e}");
                return;
            }
        }
    }
}

pub struct Gateway {
    runtime: Arc<Runtime>,
    agent: Arc<Agent>,
    provider: String,
    model: String,
    cwd: PathBuf,
    platforms: HashMap<&'static str, (Arc<dyn Platform>, UserIds)>,
    chats: Mutex<HashMap<String, Arc<Chat>>>,
    map: SessionMap,
}

impl Gateway {
    pub fn new(runtime: Arc<Runtime>, agent: Arc<Agent>, provider: &str, model: &str, cwd: PathBuf) -> Self {
        let map = SessionMap::load(runtime.home.gateway_dir().join("sessions.json"));
        Self {
            runtime,
            agent,
            provider: provider.into(),
            model: model.into(),
            cwd,
            platforms: HashMap::new(),
            chats: Mutex::default(),
            map,
        }
    }

    pub fn add_platform(&mut self, platform: Arc<dyn Platform>, allowed: UserIds) {
        if allowed.is_empty() {
            tracing::warn!(platform = platform.name(), "allowed_users 가 비어 있어 모든 사용자를 거부합니다");
        }
        self.platforms.insert(platform.name(), (platform, allowed));
    }

    /// 설정에서 켠 플랫폼을 붙인다. 토큰은 `.env`/환경 변수의 `TELEGRAM_BOT_TOKEN`, `SLACK_BOT_TOKEN`,
    /// `SLACK_APP_TOKEN`. 켰는데 토큰이 없으면 오류.
    pub fn add_configured_platforms(&mut self) -> anyhow::Result<()> {
        use anyhow::Context;
        let g = self.runtime.cfg.gateway.clone();
        let runtime = self.runtime.clone();
        let secrets = &runtime.secrets;
        if g.telegram.enabled {
            let token = secrets
                .get("TELEGRAM_BOT_TOKEN")
                .context("[gateway.telegram] 를 켰지만 TELEGRAM_BOT_TOKEN 이 없습니다 (~/.kkotge/.env)")?;
            let t = telegram::Telegram::new(&g.telegram.api_base, &token, g.telegram.require_mention_in_groups)?;
            self.add_platform(Arc::new(t), g.telegram.allowed_users.clone());
        }
        if g.slack.enabled {
            let bot =
                secrets.get("SLACK_BOT_TOKEN").context("[gateway.slack] 를 켰지만 SLACK_BOT_TOKEN 이 없습니다")?;
            let app = secrets
                .get("SLACK_APP_TOKEN")
                .context("[gateway.slack] 를 켰지만 SLACK_APP_TOKEN(xapp-, Socket Mode) 이 없습니다")?;
            self.add_platform(
                Arc::new(slack::Slack::new(&g.slack.api_base, &bot, &app)?),
                g.slack.allowed_users.clone(),
            );
        }
        Ok(())
    }

    /// 허용 목록이 비어 있는 플랫폼 (모두 거부된다).
    pub fn platforms_without_users(&self) -> Vec<&'static str> {
        let mut v: Vec<_> = self.platforms.iter().filter(|(_, (_, u))| u.is_empty()).map(|(n, _)| *n).collect();
        v.sort();
        v
    }

    pub fn platform_names(&self) -> Vec<&'static str> {
        let mut v: Vec<_> = self.platforms.keys().copied().collect();
        v.sort();
        v
    }

    /// 모든 플랫폼을 돌리며 메시지를 처리한다. `cancel` 까지.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) -> anyhow::Result<()> {
        anyhow::ensure!(!self.platforms.is_empty(), "켜진 플랫폼이 없습니다");
        let (tx, mut rx) = mpsc::channel::<Incoming>(256);
        let mut tasks = Vec::new();
        for (platform, _) in self.platforms.values() {
            let (p, tx, c) = (platform.clone(), tx.clone(), cancel.clone());
            tasks.push(tokio::spawn(async move {
                let name = p.name();
                if let Err(e) = p.run(tx, c).await {
                    tracing::error!(platform = name, "게이트웨이 플랫폼이 멈춤: {e:#}");
                }
            }));
        }
        drop(tx);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                msg = rx.recv() => match msg {
                    Some(m) => self.clone().handle(m).await,
                    None => break,
                },
            }
        }
        // 진행 중인 턴을 멈춘다.
        for chat in self.chats.lock().unwrap_or_else(|e| e.into_inner()).values() {
            if let Some(t) = chat.running().as_ref() {
                t.cancel();
            }
            chat.approver.answer(Decision::Deny);
        }
        for t in tasks {
            let _ = t.await;
        }
        Ok(())
    }

    fn chat_key(platform: &str, chat: &ChatRef) -> String {
        match &chat.thread {
            Some(t) => format!("{platform}:{}:{t}", chat.id),
            None => format!("{platform}:{}", chat.id),
        }
    }

    fn get_chat(&self, platform: &Arc<dyn Platform>, chat: &ChatRef) -> Arc<Chat> {
        let key = Self::chat_key(platform.name(), chat);
        let mut chats = self.chats.lock().unwrap_or_else(|e| e.into_inner());
        chats
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(Chat {
                    key,
                    platform: platform.clone(),
                    chat: chat.clone(),
                    session: tokio::sync::Mutex::new(None),
                    running: Mutex::default(),
                    approver: Arc::new(ChatApprover {
                        platform: platform.clone(),
                        chat: chat.clone(),
                        timeout: Duration::from_secs(self.runtime.cfg.gateway.approval_timeout_secs),
                        turn: tokio::sync::Mutex::new(()),
                        slot: Mutex::default(),
                    }),
                })
            })
            .clone()
    }

    async fn handle(self: Arc<Self>, msg: Incoming) {
        let Some((platform, allowed)) = self.platforms.get(msg.platform).cloned() else { return };
        if !allowed.contains(&msg.user) {
            tracing::warn!(platform = msg.platform, user = %msg.user, name = %msg.user_label, "허용되지 않은 사용자의 메시지");
            let _ = platform
                .send(
                    &msg.chat,
                    &format!(
                        "이 봇을 쓸 권한이 없습니다. 관리자에게 이 ID 를 알려 주세요: {}\n(설정: [gateway.{}] allowed_users)",
                        msg.user, msg.platform
                    ),
                )
                .await;
            return;
        }
        let chat = self.get_chat(&platform, &msg.chat);
        let text = msg.text.trim();
        if text.is_empty() {
            return;
        }
        // 승인을 기다리는 중이면 맨 단어 답도 받는다.
        if chat.approver.pending()
            && let Some(a) = text::parse_answer(text)
        {
            chat.approver.answer(decision(a));
            return;
        }
        match text::parse_command(text) {
            Some(Command::Help) => chat.say(text::HELP).await,
            Some(Command::Approve(a)) => {
                if !chat.approver.answer(decision(a)) {
                    chat.say("기다리는 승인 요청이 없습니다").await;
                }
            }
            Some(Command::Stop) => {
                let token = chat.running().clone();
                match token {
                    Some(t) => {
                        t.cancel();
                        chat.approver.answer(Decision::Deny);
                        chat.say("중단합니다").await;
                    }
                    None => chat.say("진행 중인 응답이 없습니다").await,
                }
            }
            Some(Command::Status) => {
                let state = if chat.is_running() { "응답 중" } else { "대기" };
                let session = self.map.get(&chat.key).map(|id| id[..8.min(id.len())].to_string());
                chat.say(&format!(
                    "모델 {}:{} · 세션 {} · {state}",
                    self.provider,
                    self.model,
                    session.as_deref().unwrap_or("(아직 없음)")
                ))
                .await;
            }
            Some(Command::New) => {
                if chat.is_running() {
                    chat.say("응답 중에는 새 대화를 시작할 수 없습니다. /stop 으로 먼저 중단하세요").await;
                    return;
                }
                let mut guard = chat.session.lock().await;
                match self.fresh_session(&chat).await {
                    Ok(s) => {
                        *guard = Some(s);
                        chat.say("새 대화를 시작했습니다").await;
                    }
                    Err(e) => chat.say(&format!("새 대화를 만들 수 없습니다: {e}")).await,
                }
            }
            Some(Command::Skill { name, rest }) => {
                let skill = self
                    .runtime
                    .cfg
                    .tools
                    .enabled
                    .iter()
                    .any(|t| t == "skills")
                    .then(|| kkotge_tools::skills::find(&self.runtime.home, &self.cwd, &self.runtime.cfg.skills, name))
                    .flatten();
                match skill.map(|s| kkotge_tools::skills::invocation_message(&s, rest)) {
                    Some(Ok(m)) => self.start_turn(chat, m).await,
                    Some(Err(e)) => chat.say(&format!("스킬을 읽을 수 없습니다: {e}")).await,
                    None => chat.say(&format!("알 수 없는 명령 /{name}. /help 를 보세요")).await,
                }
            }
            None => self.start_turn(chat, text.to_string()).await,
        }
    }

    async fn fresh_session(&self, chat: &Chat) -> anyhow::Result<Session> {
        let mut s = self.runtime.new_session(&self.agent, self.cwd.clone()).await?;
        self.attach_gate(chat, &mut s)?;
        self.map.set(&chat.key, &s.id);
        Ok(s)
    }

    fn attach_gate(&self, chat: &Chat, s: &mut Session) -> anyhow::Result<()> {
        let gate = ApprovalGate::new(&self.runtime.cfg.approvals, chat.approver.clone())
            .map_err(|e| anyhow::anyhow!("approvals 정규식 오류: {e}"))?;
        s.tools.gate = Arc::new(gate);
        Ok(())
    }

    /// 저장된 세션이 있으면 이어가고, 없거나 못 읽으면 새로 만든다.
    async fn load_session(&self, chat: &Chat) -> anyhow::Result<Session> {
        if let Some(id) = self.map.get(&chat.key) {
            match self.runtime.resume_session(&id).await {
                Ok(mut s) => {
                    self.attach_gate(chat, &mut s)?;
                    return Ok(s);
                }
                Err(e) => tracing::warn!(chat = %chat.key, "저장된 세션을 불러오지 못해 새로 시작: {e}"),
            }
        }
        self.fresh_session(chat).await
    }

    async fn start_turn(self: &Arc<Self>, chat: Arc<Chat>, input: String) {
        let started = {
            let mut running = chat.running();
            if running.is_some() {
                None
            } else {
                let c = CancellationToken::new();
                *running = Some(c.clone());
                Some(c)
            }
        };
        let Some(cancel) = started else {
            chat.say("아직 응답 중입니다. 끝난 뒤 보내거나 /stop 으로 중단하세요").await;
            return;
        };
        let gw = self.clone();
        tokio::spawn(async move {
            gw.run_turn(&chat, input, &cancel).await;
            *chat.running() = None;
        });
    }

    async fn run_turn(&self, chat: &Arc<Chat>, input: String, cancel: &CancellationToken) {
        let mut guard = chat.session.lock().await;
        if guard.is_none() {
            match self.load_session(chat).await {
                Ok(s) => *guard = Some(s),
                Err(e) => {
                    chat.say(&format!("세션을 준비하지 못했습니다: {e}")).await;
                    return;
                }
            }
        }
        let Some(session) = guard.as_mut() else { return };

        let done = CancellationToken::new();
        let typing = {
            let (p, c, done) = (chat.platform.clone(), chat.chat.clone(), done.clone());
            tokio::spawn(async move {
                loop {
                    p.typing(&c).await;
                    tokio::select! {
                        _ = done.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(4)) => {}
                    }
                }
            })
        };
        let (etx, erx) = mpsc::unbounded_channel();
        let progress = tokio::spawn(progress_loop(
            chat.platform.clone(),
            chat.chat.clone(),
            erx,
            self.runtime.cfg.gateway.show_tool_progress,
        ));

        let start = session.conversation.len();
        let result = self.agent.run_turn(session, input, &etx, cancel).await;
        drop(etx);
        let _ = progress.await;
        done.cancel();
        let _ = typing.await;

        let answer = session.conversation.messages()[start.min(session.conversation.len())..].iter().rev().find_map(
            |m| match m {
                Message::Assistant { content: Some(c), .. } if !c.trim().is_empty() => Some(c.trim().to_string()),
                _ => None,
            },
        );
        let note = match &result {
            Ok(TurnOutcome::Completed) => None,
            Ok(TurnOutcome::Interrupted) => Some("⏹ 중단했습니다".to_string()),
            Ok(TurnOutcome::BudgetExhausted) => {
                Some("한 턴의 모델 호출 한도에 닿아 멈췄습니다. 계속하려면 메시지를 보내세요".into())
            }
            Ok(TurnOutcome::Refused) => Some("모델이 이 요청을 거절했습니다".into()),
            Err(e) => Some(format!("오류: {e}")),
        };
        let reply = match (answer, note) {
            (Some(a), Some(n)) => format!("{a}\n\n{n}"),
            (Some(a), None) => a,
            (None, Some(n)) => n,
            (None, None) => "(응답이 비어 있습니다)".into(),
        };
        chat.say(&reply).await;
    }
}

fn decision(a: Answer) -> Decision {
    match a {
        Answer::Once => Decision::Once,
        Answer::Session => Decision::Session,
        Answer::Deny => Decision::Deny,
    }
}

/// 도구 진행 상황을 상태 메시지 하나로 보여 준다. 고치기는 1.5초에 한 번까지.
async fn progress_loop(
    platform: Arc<dyn Platform>,
    chat: ChatRef,
    mut rx: mpsc::UnboundedReceiver<AgentEvent>,
    enabled: bool,
) {
    const KEEP: usize = 8;
    const EVERY: Duration = Duration::from_millis(1500);
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut msg_id: Option<String> = None;
    let mut dirty = false;
    let mut last = Instant::now() - EVERY;
    let render = |lines: &[String], total: usize, done: bool| {
        let head = if done { format!("✓ 도구 {total}회 실행") } else { "⏳ 작업 중…".to_string() };
        let skipped = total.saturating_sub(lines.len());
        let mut s = head;
        if skipped > 0 && !done {
            s.push_str(&format!("\n… (앞의 {skipped}개 생략)"));
        }
        if !done {
            for l in lines {
                s.push('\n');
                s.push_str(l);
            }
        }
        s
    };
    loop {
        let ev = tokio::select! {
            ev = rx.recv() => ev,
            _ = tokio::time::sleep(EVERY), if dirty => {
                // 쉬는 동안 쌓인 변경을 내보낸다.
                Some(AgentEvent::ModelCallEnd)
            }
        };
        let Some(ev) = ev else { break };
        if !enabled {
            continue;
        }
        let line = match ev {
            AgentEvent::ToolStart { name, summary, .. } => {
                total += 1;
                Some(format!("⏺ {name} {}", kkotge_tools::truncate_chars(&summary, 80)))
            }
            AgentEvent::ToolEnd { ok: false, name, preview, .. } => {
                Some(format!("  ✗ {name}: {}", kkotge_tools::truncate_chars(&preview, 80)))
            }
            AgentEvent::SubagentProgress { task, message } => {
                Some(format!("  ↳ [{task}] {}", kkotge_tools::truncate_chars(message.lines().next().unwrap_or(""), 80)))
            }
            AgentEvent::Notice(n) => Some(format!("! {}", kkotge_tools::truncate_chars(&n, 120))),
            _ => None,
        };
        if let Some(l) = line {
            lines.push(l);
            if lines.len() > KEEP {
                lines.remove(0);
            }
            dirty = true;
        }
        if dirty && last.elapsed() >= EVERY {
            let text = render(&lines, total, false);
            match &msg_id {
                None => msg_id = platform.send(&chat, &text).await.ok().flatten(),
                Some(id) => {
                    let _ = platform.edit(&chat, id, &text).await;
                }
            }
            dirty = false;
            last = Instant::now();
        }
    }
    if enabled && total > 0 {
        let text = render(&lines, total, true);
        match &msg_id {
            Some(id) => {
                let _ = platform.edit(&chat, id, &text).await;
            }
            None => {
                let _ = platform.send(&chat, &text).await;
            }
        }
    }
}
