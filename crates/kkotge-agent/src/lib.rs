//! 에이전트.
//!
//! - [`prompt`]: 시스템 프롬프트 조립 (세션 시작 때 한 번, 이후 고정)
//! - [`compress`]: 컨텍스트 압축 (이력을 바꾸는 유일한 경로)
//! - [`agent`]: 턴 루프 — 모델 호출, 재시도, 도구 배치 실행, 중단 처리
//! - [`delegate`]: 서브에이전트 위임 도구 (`delegate_task`)
//! - [`runtime`]: 설정·저장소·승인자를 묶어 에이전트와 세션을 만든다

pub mod agent;
pub mod compress;
pub mod delegate;
pub mod prompt;
pub mod runtime;

pub use agent::{Agent, AgentError, AgentSettings, Session, TurnOutcome};
pub use runtime::Runtime;
