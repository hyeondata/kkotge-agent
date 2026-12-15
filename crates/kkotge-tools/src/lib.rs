//! 도구.
//!
//! - [`Tool`]: 도구 하나의 계약 (스펙, 읽기 전용 여부, 실행)
//! - [`ToolRegistry`]: 켠 도구 목록. 세션 시작 때 한 번 만들고 바꾸지 않는다 (프롬프트 캐시 보존).
//! - [`ToolContext`]: 실행 중 도구가 쓰는 공유 상태 (작업 디렉터리, 승인 게이트, 취소 토큰 등)
//! - [`approval`]: 위험 명령 탐지와 승인
//! - 내장 도구: [`files`], [`terminal`], [`todo`], [`memory`], [`session_search`], [`web`], [`docs`], [`skills`]

pub mod approval;
pub mod docs;
pub mod files;
pub mod memory;
pub mod session_search;
pub mod skills;
pub mod terminal;
pub mod todo;
pub mod web;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kkotge_config::{Home, SkillsConfig};
use kkotge_core::{EventTx, ToolCall, ToolSpec, validate_args};
use kkotge_store::Store;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use approval::{ApprovalGate, ApprovalRequest, Approver, Decision};

/// 모델에게 그대로 보여 줄 도구 오류.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError(pub String);

impl<T: std::fmt::Display> From<T> for ToolError {
    fn from(e: T) -> Self {
        ToolError(e.to_string())
    }
}

pub type ToolResult = Result<String, ToolError>;

/// 도구 실행에 필요한 설정값.
#[derive(Clone, Debug)]
pub struct ToolSettings {
    pub terminal_timeout_secs: u64,
    pub memory_char_limit: usize,
    pub user_char_limit: usize,
    pub skills: SkillsConfig,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            terminal_timeout_secs: 180,
            memory_char_limit: 2_200,
            user_char_limit: 1_375,
            skills: SkillsConfig::default(),
        }
    }
}

/// 도구가 공유하는 상태. 모든 필드가 `Arc` 라서 복제가 싸다.
#[derive(Clone)]
pub struct ToolContext {
    pub session_id: String,
    pub home: Home,
    /// 터미널의 `cd` 가 반영되는 현재 작업 디렉터리.
    pub cwd: Arc<Mutex<PathBuf>>,
    pub gate: Arc<ApprovalGate>,
    pub todos: Arc<Mutex<Vec<todo::TodoItem>>>,
    pub store: Option<Store>,
    pub settings: Arc<ToolSettings>,
    /// 웹 도구 설정과 HTTP 클라이언트.
    pub web: Arc<kkotge_web::WebEnv>,
    pub cancel: CancellationToken,
    /// 턴 동안 화면에 진행 상황을 보낼 채널 (하위 에이전트 진행 표시 등). 턴 밖에서는 None.
    pub events: Option<EventTx>,
}

impl ToolContext {
    pub fn cwd(&self) -> PathBuf {
        self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_cwd(&self, dir: PathBuf) {
        *self.cwd.lock().unwrap_or_else(|e| e.into_inner()) = dir;
    }

    /// 상대 경로는 현재 작업 디렉터리 기준, `~` 는 홈 디렉터리로 푼다.
    pub fn resolve(&self, path: &str) -> PathBuf {
        let p = if let Some(rest) = path.strip_prefix("~/") {
            std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(rest)
        } else {
            PathBuf::from(path)
        };
        if p.is_absolute() { p } else { self.cwd().join(p) }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// 이 도구가 속한 툴셋 (설정의 `tools.enabled` 와 맞춘다).
    fn toolset(&self) -> &'static str;
    /// 상태를 바꾸지 않아 다른 읽기 전용 도구와 동시에 실행해도 되는지.
    fn read_only(&self) -> bool {
        false
    }
    /// UI 에 한 줄로 보여 줄 호출 요약.
    fn summarize(&self, args: &Value) -> String {
        compact_json(args, 120)
    }
    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult;
}

/// 실행 결과.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
}

pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
    max_result_chars: usize,
}

impl ToolRegistry {
    pub fn new(max_result_chars: usize) -> Self {
        Self { tools: Vec::new(), max_result_chars }
    }

    /// 켠 툴셋의 내장 도구로 레지스트리를 만든다. 순서는 고정이다 (캐시 안정성).
    pub fn builtin(enabled: &[String], max_result_chars: usize) -> Self {
        let all: Vec<Arc<dyn Tool>> = vec![
            Arc::new(files::ReadFile),
            Arc::new(files::WriteFile),
            Arc::new(files::Patch),
            Arc::new(files::SearchFiles),
            Arc::new(terminal::Terminal),
            Arc::new(todo::TodoList),
            Arc::new(memory::MemoryTool),
            Arc::new(session_search::SessionSearch),
            Arc::new(web::WebSearch),
            Arc::new(web::WebFetch),
            Arc::new(docs::DocSearch),
            Arc::new(docs::DocIndex),
            Arc::new(skills::SkillView),
            Arc::new(skills::SkillManage),
        ];
        let mut reg = Self::new(max_result_chars);
        for t in all {
            if enabled.iter().any(|e| e == t.toolset()) {
                reg.register(t);
            }
        }
        reg
    }

    /// 이름이 겹치면 나중 것을 무시하고 false 를 돌려준다.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> bool {
        let name = tool.spec().name;
        if self.get(&name).is_some() {
            return false;
        }
        self.tools.push(tool);
        true
    }

    /// 조건에 맞는 도구만 담은 새 레지스트리 (순서 유지).
    pub fn subset(&self, keep: impl Fn(&dyn Tool) -> bool) -> Self {
        Self {
            tools: self.tools.iter().filter(|t| keep(t.as_ref())).cloned().collect(),
            max_result_chars: self.max_result_chars,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.spec().name == name)
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.spec().name).collect()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    pub fn is_read_only(&self, name: &str) -> bool {
        self.get(name).is_some_and(|t| t.read_only())
    }

    pub fn summarize(&self, call: &ToolCall) -> String {
        match (self.get(&call.name), call.parse_arguments()) {
            (Some(t), Ok(args)) => t.summarize(&args),
            _ => truncate_chars(&call.arguments, 120),
        }
    }

    /// 도구 호출 하나를 실행한다. 인자 파싱과 스키마 검증을 먼저 한다.
    pub async fn execute(&self, call: &ToolCall, cx: &ToolContext) -> ToolOutcome {
        let Some(tool) = self.get(&call.name) else {
            return error(format!("알 수 없는 도구 `{}`. 사용 가능한 도구: {}", call.name, self.names().join(", ")));
        };
        let args = match call.parse_arguments() {
            Ok(v) => v,
            Err(e) => {
                return error(format!(
                    "도구 인자가 올바른 JSON 이 아닙니다 ({e}). 출력이 잘렸을 수 있으니 더 작은 단위로 다시 호출하세요."
                ));
            }
        };
        if let Err(e) = validate_args(&tool.spec().parameters, &args) {
            return error(format!("도구 인자 검증 실패: {e}"));
        }
        match tool.call(args, cx).await {
            Ok(out) => ToolOutcome { content: self.limit(out, cx, &call.id), is_error: false },
            Err(ToolError(msg)) => error(msg),
        }
    }

    /// 결과가 너무 길면 원문을 spillover 파일로 남기고 앞 40% / 뒤 60% 만 보낸다.
    fn limit(&self, out: String, cx: &ToolContext, call_id: &str) -> String {
        if out.chars().count() <= self.max_result_chars {
            return out;
        }
        let mut note = String::new();
        let dir = cx.home.spillover_dir();
        let file = dir.join(format!("{}-{}.txt", short(&cx.session_id), sanitize(call_id)));
        if std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&file, &out)).is_ok() {
            note = format!(" 전체 출력: {}", file.display());
        }
        head_tail(&out, self.max_result_chars, &note)
    }
}

fn error(msg: String) -> ToolOutcome {
    ToolOutcome { content: msg, is_error: true }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// 앞 40% 와 뒤 60% 를 남기고 가운데를 생략한다.
pub fn head_tail(text: &str, max_chars: usize, note: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let head = max_chars * 2 / 5;
    let tail = max_chars - head;
    let omitted = chars.len() - head - tail;
    format!(
        "{}\n\n… [{omitted}자 생략.{note}] …\n\n{}",
        chars[..head].iter().collect::<String>(),
        chars[chars.len() - tail..].iter().collect::<String>()
    )
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

fn compact_json(v: &Value, max: usize) -> String {
    truncate_chars(&v.to_string().replace('\n', " "), max)
}

/// `path` 를 `base` 기준 상대 경로로 보여 준다 (밖이면 절대 경로).
pub fn display_path(path: &Path, base: &Path) -> String {
    path.strip_prefix(base).map(|p| p.display().to_string()).unwrap_or_else(|_| path.display().to_string())
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use kkotge_config::ApprovalsConfig;

    pub struct AlwaysAllow;
    #[async_trait]
    impl Approver for AlwaysAllow {
        async fn ask(&self, _req: &ApprovalRequest) -> Decision {
            Decision::Once
        }
    }

    pub fn context(dir: &Path) -> ToolContext {
        let gate = ApprovalGate::new(&ApprovalsConfig::default(), Arc::new(AlwaysAllow)).unwrap();
        ToolContext {
            session_id: "test-session".into(),
            home: Home::new(dir.join(".home")),
            cwd: Arc::new(Mutex::new(dir.to_path_buf())),
            gate: Arc::new(gate),
            todos: Arc::default(),
            store: None,
            settings: Arc::new(ToolSettings::default()),
            web: Arc::default(),
            cancel: CancellationToken::new(),
            events: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_keeps_both_ends() {
        let s: String = (0..100).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let out = head_tail(&s, 10, "");
        assert!(out.starts_with("abcd"));
        assert!(out.ends_with(&s[94..]));
        assert!(out.contains("90자 생략"));
    }

    #[tokio::test]
    async fn registry_rejects_bad_args_before_running() {
        let dir = tempfile::tempdir().unwrap();
        let cx = testutil::context(dir.path());
        let reg = ToolRegistry::builtin(&["files".to_string()], 1000);
        assert_eq!(reg.names(), vec!["read_file", "write_file", "patch", "search_files"]);
        let bad_json = ToolCall { id: "1".into(), name: "read_file".into(), arguments: "{\"path\": ".into() };
        assert!(reg.execute(&bad_json, &cx).await.content.contains("JSON"));
        let missing = ToolCall { id: "2".into(), name: "read_file".into(), arguments: "{}".into() };
        assert!(reg.execute(&missing, &cx).await.content.contains("path"));
        let unknown = ToolCall { id: "3".into(), name: "nope".into(), arguments: "{}".into() };
        let out = reg.execute(&unknown, &cx).await;
        assert!(out.is_error && out.content.contains("read_file"));
    }

    #[tokio::test]
    async fn long_results_spill_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let cx = testutil::context(dir.path());
        std::fs::write(dir.path().join("big.txt"), "x".repeat(5000)).unwrap();
        let reg = ToolRegistry::builtin(&["files".to_string()], 500);
        let call = ToolCall { id: "c1".into(), name: "read_file".into(), arguments: r#"{"path":"big.txt"}"#.into() };
        let out = reg.execute(&call, &cx).await;
        assert!(!out.is_error);
        assert!(out.content.contains("전체 출력"));
        assert!(cx.home.spillover_dir().join("test-ses-c1.txt").exists());
    }
}
