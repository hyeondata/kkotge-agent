//! memory 도구: 세션을 넘어 유지되는 기억.
//!
//! `memories/MEMORY.md` (환경·프로젝트 사실) 와 `memories/USER.md` (사용자 선호) 두 파일에
//! `§` 줄로 구분한 항목을 저장한다. 세션 시작 때의 내용이 시스템 프롬프트에 고정되므로
//! (프롬프트 캐시 보존) 이 도구로 바꾼 내용은 다음 세션부터 반영된다.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use kkotge_config::Home;
use kkotge_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolResult};

const SEPARATOR: &str = "\n§\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Memory,
    User,
}

impl Target {
    fn file(self, home: &Home) -> PathBuf {
        home.memories_dir().join(match self {
            Target::Memory => "MEMORY.md",
            Target::User => "USER.md",
        })
    }
}

pub fn read_entries(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .split(SEPARATOR)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 시스템 프롬프트에 넣을 스냅샷 (memory, user).
pub fn snapshot(home: &Home) -> (Option<String>, Option<String>) {
    let read = |t: Target| {
        let entries = read_entries(&t.file(home));
        (!entries.is_empty()).then(|| entries.join(SEPARATOR))
    };
    (read(Target::Memory), read(Target::User))
}

/// 비밀값처럼 보이는 내용은 저장하지 않는다.
fn looks_secret(s: &str) -> bool {
    const MARKERS: &[&str] = &["-----BEGIN", "sk-ant-", "sk-proj-", "ghp_", "github_pat_", "AKIA", "xoxb-", "xoxp-"];
    MARKERS.iter().any(|m| s.contains(m))
}

pub struct MemoryTool;

#[derive(Deserialize)]
struct Args {
    action: String,
    target: Target,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    old_text: Option<String>,
}

#[async_trait]
impl Tool for MemoryTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory".into(),
            description: "다음 세션에도 기억할 내용을 저장한다. target=memory 는 환경·프로젝트·도구에 관한 사실, \
                target=user 는 사용자의 선호와 작업 방식. 한 번만 쓰일 정보나 비밀값은 저장하지 않는다. \
                용량이 차면 replace 나 remove 로 정리한다. 변경은 다음 세션부터 시스템 프롬프트에 반영된다."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["add", "replace", "remove"]},
                    "target": {"type": "string", "enum": ["memory", "user"]},
                    "content": {"type": "string", "description": "add/replace 할 새 항목"},
                    "old_text": {"type": "string", "description": "replace/remove 할 항목을 가리키는 고유한 부분 문자열"}
                },
                "required": ["action", "target"],
                "additionalProperties": false
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "memory"
    }
    fn summarize(&self, args: &Value) -> String {
        format!("{} {}", args["action"].as_str().unwrap_or("?"), args["target"].as_str().unwrap_or("?"))
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: Args = serde_json::from_value(args).map_err(|e| format!("인자 오류: {e}"))?;
        let limit = match a.target {
            Target::Memory => cx.settings.memory_char_limit,
            Target::User => cx.settings.user_char_limit,
        };
        let path = a.target.file(&cx.home);
        let mut entries = read_entries(&path);

        let find_one = |entries: &[String], old: Option<&str>| -> Result<usize, ToolError> {
            let old = old.filter(|s| !s.trim().is_empty()).ok_or_else(|| ToolError("old_text 가 필요합니다".into()))?;
            let matches: Vec<usize> =
                entries.iter().enumerate().filter(|(_, e)| e.contains(old)).map(|(i, _)| i).collect();
            match matches.len() {
                0 => Err(ToolError(format!("`{old}` 를 포함한 항목이 없습니다"))),
                1 => Ok(matches[0]),
                n => Err(ToolError(format!("`{old}` 가 {n}개 항목에 있습니다. 더 구체적으로 쓰세요"))),
            }
        };
        let content = || -> Result<String, ToolError> {
            let c = a
                .content
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError("content 가 필요합니다".into()))?;
            if looks_secret(c) {
                return Err(ToolError("비밀값으로 보이는 내용은 기억에 저장하지 않습니다".into()));
            }
            if c.contains('§') {
                return Err(ToolError("항목에 `§` 문자는 쓸 수 없습니다".into()));
            }
            Ok(c.to_string())
        };

        let verb = match a.action.as_str() {
            "add" => {
                let c = content()?;
                if entries.contains(&c) {
                    return Ok("이미 같은 항목이 있습니다".into());
                }
                entries.push(c);
                "추가"
            }
            "replace" => {
                let i = find_one(&entries, a.old_text.as_deref())?;
                entries[i] = content()?;
                "교체"
            }
            "remove" => {
                let i = find_one(&entries, a.old_text.as_deref())?;
                entries.remove(i);
                "삭제"
            }
            other => return Err(ToolError(format!("알 수 없는 action `{other}`"))),
        };
        let joined = entries.join(SEPARATOR);
        let used = joined.chars().count();
        if used > limit {
            return Err(ToolError(format!(
                "용량 초과 ({used}/{limit}자). 기존 항목을 replace 로 합치거나 remove 로 정리한 뒤 다시 시도하세요"
            )));
        }
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(&path, if joined.is_empty() { joined.clone() } else { format!("{joined}\n") }).await?;
        Ok(format!("{verb} 완료 ({used}/{limit}자). 다음 세션부터 반영됩니다."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::context;

    #[tokio::test]
    async fn add_replace_remove_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let t = MemoryTool;
        t.call(json!({"action": "add", "target": "user", "content": "한국어로 답한다"}), &cx).await.unwrap();
        t.call(json!({"action": "add", "target": "user", "content": "Rust 를 선호"}), &cx).await.unwrap();
        t.call(
            json!({"action": "replace", "target": "user", "old_text": "Rust", "content": "Rust 와 Python 사용"}),
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(snapshot(&cx.home).1.unwrap(), "한국어로 답한다\n§\nRust 와 Python 사용");
        t.call(json!({"action": "remove", "target": "user", "old_text": "한국어"}), &cx).await.unwrap();
        assert_eq!(snapshot(&cx.home).1.unwrap(), "Rust 와 Python 사용");
        assert!(t.call(json!({"action": "add", "target": "memory", "content": "key sk-ant-xxxx"}), &cx).await.is_err());
        let big = "x".repeat(3000);
        assert!(
            t.call(json!({"action": "add", "target": "memory", "content": big}), &cx)
                .await
                .unwrap_err()
                .0
                .contains("용량")
        );
    }
}
