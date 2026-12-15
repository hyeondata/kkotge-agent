//! todo_list 도구: 세션 동안 유지되는 작업 목록.

use async_trait::async_trait;
use kkotge_core::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolResult};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

pub fn render(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "(작업 목록이 비어 있습니다)".into();
    }
    items
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mark = match t.status {
                TodoStatus::Pending => "[ ]",
                TodoStatus::InProgress => "[~]",
                TodoStatus::Completed => "[x]",
            };
            format!("{mark} {}. {}", i + 1, t.content)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct TodoList;

#[derive(Deserialize)]
struct Args {
    #[serde(default)]
    todos: Option<Vec<TodoItem>>,
}

#[async_trait]
impl Tool for TodoList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo_list".into(),
            description: "여러 단계로 된 작업의 진행 목록을 관리한다. todos 를 주면 목록 전체를 바꾸고, \
                없으면 현재 목록을 돌려준다. 진행 중(in_progress)은 한 번에 하나만 둔다."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "additionalProperties": false
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "todo"
    }
    fn summarize(&self, args: &Value) -> String {
        match args["todos"].as_array() {
            Some(t) => format!("{}개 항목", t.len()),
            None => "조회".into(),
        }
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: Args = serde_json::from_value(args).map_err(|e| format!("인자 오류: {e}"))?;
        let mut todos = cx.todos.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(new) = a.todos {
            *todos = new;
        }
        Ok(render(&todos))
    }
}
