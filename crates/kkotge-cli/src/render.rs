//! 에이전트 이벤트를 터미널에 그린다.

use std::io::{IsTerminal, Write};

use kkotge_core::{AgentEvent, Usage};
use tokio::sync::mpsc::UnboundedReceiver;

pub struct Style {
    color: bool,
}

impl Style {
    pub fn detect() -> Self {
        Self { color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() }
    }
    fn paint(&self, code: &str, s: &str) -> String {
        if self.color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }
    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }
    pub fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }
}

#[derive(PartialEq)]
enum Mode {
    Start,
    Text,
    Reasoning,
    Line,
}

/// 이벤트 채널이 닫힐 때까지 출력한다. 턴 동안의 사용량 합계를 돌려준다.
pub async fn render(mut rx: UnboundedReceiver<AgentEvent>, show_reasoning: bool) -> Usage {
    let st = Style::detect();
    let mut out = std::io::stdout();
    let mut mode = Mode::Start;
    let mut usage = Usage::default();
    let newline_if_needed = |mode: &mut Mode, out: &mut std::io::Stdout| {
        if matches!(mode, Mode::Text | Mode::Reasoning) {
            let _ = writeln!(out);
        }
        *mode = Mode::Line;
    };
    while let Some(ev) = rx.recv().await {
        match ev {
            AgentEvent::TextDelta(t) => {
                if mode == Mode::Reasoning {
                    let _ = writeln!(out);
                }
                mode = Mode::Text;
                let _ = write!(out, "{t}");
            }
            AgentEvent::ReasoningDelta(t) => {
                if !show_reasoning {
                    continue;
                }
                if mode != Mode::Reasoning {
                    newline_if_needed(&mut mode, &mut out);
                    mode = Mode::Reasoning;
                }
                let _ = write!(out, "{}", st.dim(&t));
            }
            AgentEvent::ModelCallEnd => newline_if_needed(&mut mode, &mut out),
            AgentEvent::ToolStart { name, summary, .. } => {
                newline_if_needed(&mut mode, &mut out);
                let _ = writeln!(out, "{} {} {}", st.cyan("⏺"), st.bold(&name), st.dim(&summary));
            }
            AgentEvent::ToolEnd { ok, preview, elapsed_ms, .. } => {
                let mark = if ok { st.green("  ⎿") } else { st.red("  ⎿ 실패:") };
                let _ = writeln!(out, "{mark} {} {}", st.dim(&preview), st.dim(&format!("({elapsed_ms}ms)")));
            }
            AgentEvent::Usage(u) => usage += u,
            AgentEvent::Retry { attempt, wait_secs, reason } => {
                newline_if_needed(&mut mode, &mut out);
                let _ = writeln!(out, "{}", st.yellow(&format!("↻ 재시도 {attempt}회째, {wait_secs}초 뒤: {reason}")));
            }
            AgentEvent::Compressed { before_tokens, after_tokens } => {
                newline_if_needed(&mut mode, &mut out);
                let _ = writeln!(out, "{}", st.dim(&format!("◇ 대화 압축: ~{before_tokens} → ~{after_tokens} 토큰")));
            }
            AgentEvent::SubagentProgress { task, message } => {
                newline_if_needed(&mut mode, &mut out);
                let line = message.lines().next().unwrap_or("");
                let short: String = line.chars().take(120).collect();
                let _ = writeln!(out, "{}", st.dim(&format!("  ↳ [{task}] {short}")));
            }
            AgentEvent::Notice(n) => {
                newline_if_needed(&mut mode, &mut out);
                let _ = writeln!(out, "{}", st.yellow(&format!("! {n}")));
            }
        }
        let _ = out.flush();
    }
    if matches!(mode, Mode::Text | Mode::Reasoning) {
        let _ = writeln!(out);
    }
    usage
}

pub fn usage_line(u: &Usage) -> String {
    format!(
        "입력 {} (캐시 읽기 {}, 캐시 쓰기 {}) · 출력 {}",
        u.total_input(),
        u.cache_read_tokens,
        u.cache_write_tokens,
        u.output_tokens
    )
}
