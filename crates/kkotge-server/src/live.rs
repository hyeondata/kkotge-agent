//! 서버 메모리에 올라온 세션: 턴 실행, 브라우저 승인, 이벤트 방송.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kkotge_agent::{Agent, Session};
use kkotge_core::Message;
use kkotge_tools::{ApprovalRequest, Approver, Decision};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::wire;

/// 한 세션의 승인 요청을 브라우저로 보내고 답을 기다린다.
pub struct WebApprover {
    tx: broadcast::Sender<Value>,
    /// 턴 동안에는 승인 이벤트를 턴 이벤트와 같은 전달 작업으로 보내 순서를 지킨다 (도구 시작 → 승인 요청).
    ordered: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    pending: Mutex<BTreeMap<u64, (ApprovalRequest, oneshot::Sender<Decision>)>>,
    next: AtomicU64,
    timeout: Duration,
}

impl WebApprover {
    pub fn new(tx: broadcast::Sender<Value>, timeout: Duration) -> Self {
        Self { tx, ordered: Mutex::default(), pending: Mutex::default(), next: AtomicU64::new(1), timeout }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, (ApprovalRequest, oneshot::Sender<Decision>)>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 턴 중이면 순서 보존 채널로, 아니면 바로 방송한다.
    fn emit(&self, v: Value) {
        let ordered = self.ordered.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let v = match ordered {
            Some(o) => match o.send(v) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => v,
        };
        let _ = self.tx.send(v);
    }

    fn set_ordered(&self, o: Option<mpsc::UnboundedSender<Value>>) {
        *self.ordered.lock().unwrap_or_else(|e| e.into_inner()) = o;
    }

    /// 답을 전달한다. 이미 끝난 요청이면 false.
    pub fn resolve(&self, id: u64, decision: Decision) -> bool {
        let Some((_, reply)) = self.lock().remove(&id) else { return false };
        let _ = reply.send(decision);
        self.emit(json!({"type": "approval_resolved", "id": id, "decision": decision_str(decision)}));
        true
    }

    /// 대기 중인 요청을 모두 거부한다 (턴 중단 시).
    pub fn deny_all(&self) {
        let ids: Vec<u64> = self.lock().keys().copied().collect();
        for id in ids {
            self.resolve(id, Decision::Deny);
        }
    }

    /// 새로 접속한 브라우저에 다시 보여 줄 대기 중 요청.
    pub fn pending_events(&self) -> Vec<Value> {
        self.lock().iter().map(|(id, (req, _))| wire::approval(*id, req)).collect()
    }
}

pub fn decision_str(d: Decision) -> &'static str {
    match d {
        Decision::Once => "once",
        Decision::Session => "session",
        Decision::Deny => "deny",
    }
}

#[async_trait]
impl Approver for WebApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Decision {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, wait) = oneshot::channel();
        self.lock().insert(id, (req.clone(), reply));
        self.emit(wire::approval(id, req));
        match tokio::time::timeout(self.timeout, wait).await {
            Ok(Ok(d)) => d,
            _ => {
                // 시간 초과: 대기 목록에서 지우고 거부로 끝낸다.
                if self.lock().remove(&id).is_some() {
                    self.emit(json!({"type": "approval_resolved", "id": id, "decision": "deny", "timeout": true}));
                }
                Decision::Deny
            }
        }
    }
}

pub struct LiveSession {
    pub id: String,
    session: tokio::sync::Mutex<Session>,
    pub tx: broadcast::Sender<Value>,
    running: Mutex<Option<CancellationToken>>,
    pub approver: Arc<WebApprover>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Busy;

impl LiveSession {
    pub fn new(session: Session, tx: broadcast::Sender<Value>, approver: Arc<WebApprover>) -> Self {
        Self {
            id: session.id.clone(),
            session: tokio::sync::Mutex::new(session),
            tx,
            running: Mutex::default(),
            approver,
        }
    }

    fn running(&self) -> std::sync::MutexGuard<'_, Option<CancellationToken>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.running().is_some()
    }

    /// 턴 실행 중이 아니면 대화 이력. 실행 중이면 None (호출자는 저장소에서 읽는다).
    pub fn try_messages(&self) -> Option<(Vec<Message>, kkotge_core::Usage)> {
        self.session.try_lock().ok().map(|s| (s.conversation.messages().to_vec(), s.usage))
    }

    /// 백그라운드에서 턴을 시작한다. 이미 실행 중이면 `Busy`.
    pub fn start_turn(self: &Arc<Self>, agent: Arc<Agent>, text: String) -> Result<(), Busy> {
        let cancel = {
            let mut running = self.running();
            if running.is_some() {
                return Err(Busy);
            }
            let c = CancellationToken::new();
            *running = Some(c.clone());
            c
        };
        let live = self.clone();
        tokio::spawn(async move {
            let _ = live.tx.send(json!({"type": "turn_start", "text": text}));
            let mut session = live.session.lock().await;
            let (etx, mut erx) = mpsc::unbounded_channel();
            let (otx, mut orx) = mpsc::unbounded_channel::<Value>();
            live.approver.set_ordered(Some(otx));
            let btx = live.tx.clone();
            // biased: 승인 요청보다 먼저 보낸 턴 이벤트(도구 시작 등)는 항상 먼저 내보낸다.
            let forward = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        ev = erx.recv() => match ev {
                            Some(ev) => { let _ = btx.send(wire::event(&ev)); }
                            None => break,
                        },
                        Some(v) = orx.recv() => { let _ = btx.send(v); }
                    }
                }
                orx
            });
            let result = agent.run_turn(&mut session, text, &etx, &cancel).await;
            drop(etx);
            live.approver.set_ordered(None);
            if let Ok(mut orx) = forward.await {
                while let Ok(v) = orx.try_recv() {
                    let _ = live.tx.send(v);
                }
            }
            let end = match &result {
                Ok(o) => json!({"type": "turn_end", "outcome": wire::outcome(o), "usage": wire::usage(&session.usage)}),
                Err(e) => {
                    json!({"type": "turn_end", "outcome": "error", "error": e.to_string(), "usage": wire::usage(&session.usage)})
                }
            };
            drop(session);
            *live.running() = None;
            let _ = live.tx.send(end);
        });
        Ok(())
    }

    /// 실행 중인 턴을 중단한다. 실행 중이 아니면 false.
    pub fn cancel(&self) -> bool {
        let token = self.running().clone();
        match token {
            Some(t) => {
                t.cancel();
                self.approver.deny_all();
                true
            }
            None => false,
        }
    }
}
