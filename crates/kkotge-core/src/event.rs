use crate::usage::Usage;

/// 에이전트가 턴 도중 내보내는 이벤트. CLI 등 프론트엔드는 이것만 보고 화면을 그린다.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
    /// 모델 응답 텍스트 조각.
    TextDelta(String),
    /// 모델 추론 요약 조각.
    ReasoningDelta(String),
    /// 한 번의 모델 호출이 끝남 (다음 출력은 새 단락).
    ModelCallEnd,
    ToolStart {
        id: String,
        name: String,
        summary: String,
    },
    ToolEnd {
        id: String,
        name: String,
        ok: bool,
        preview: String,
        elapsed_ms: u128,
    },
    Usage(Usage),
    Retry {
        attempt: u32,
        wait_secs: u64,
        reason: String,
    },
    Compressed {
        before_tokens: usize,
        after_tokens: usize,
    },
    Notice(String),
    /// 하위 에이전트(`delegate_task`)의 진행 상황. `task` 는 1부터.
    SubagentProgress {
        task: usize,
        message: String,
    },
}

pub type EventTx = tokio::sync::mpsc::UnboundedSender<AgentEvent>;
