//! 터미널에서 위험한 작업 승인을 묻는다.

use std::io::{BufRead, IsTerminal, Write};

use async_trait::async_trait;
use kkotge_tools::{ApprovalRequest, Approver, Decision};
use tokio::sync::Mutex;

use crate::render::Style;

pub struct TerminalApprover {
    /// 병렬 도구가 동시에 물어도 프롬프트가 섞이지 않게 한다.
    lock: Mutex<()>,
}

impl TerminalApprover {
    pub fn new() -> Self {
        Self { lock: Mutex::new(()) }
    }
}

#[async_trait]
impl Approver for TerminalApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Decision {
        if !std::io::stdin().is_terminal() {
            return Decision::Deny;
        }
        let _guard = self.lock.lock().await;
        let req = req.clone();
        tokio::task::spawn_blocking(move || {
            let st = Style::detect();
            let mut out = std::io::stderr();
            let _ = writeln!(out, "\n{} {}", st.yellow("⚠ 승인 필요:"), st.bold(&req.tool));
            let _ = writeln!(out, "  {}", req.detail);
            let _ = writeln!(out, "  {}", st.dim(&format!("이유: {}", req.reason)));
            let _ = write!(out, "  허용할까요? [y]한 번 / [s]이 세션 동안 / [N]거부: ");
            let _ = out.flush();
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line).is_err() {
                return Decision::Deny;
            }
            match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" | "ㅛ" => Decision::Once,
                "s" | "session" | "ㄴ" => Decision::Session,
                _ => Decision::Deny,
            }
        })
        .await
        .unwrap_or(Decision::Deny)
    }
}
