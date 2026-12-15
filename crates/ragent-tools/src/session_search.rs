//! session_search 도구: 지난 세션의 대화를 검색한다.

use async_trait::async_trait;
use ragent_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolResult};

pub struct SessionSearch;

#[derive(Deserialize)]
struct Args {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for SessionSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "session_search".into(),
            description: "지난 세션들의 대화 내용을 키워드로 검색한다. 사용자가 예전에 한 작업이나 결정을 \
                언급할 때 쓴다. 현재 세션은 제외된다."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer", "description": "기본 8, 최대 30"}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "session_search"
    }
    fn read_only(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        args["query"].as_str().unwrap_or("?").to_string()
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: Args = serde_json::from_value(args).map_err(|e| format!("인자 오류: {e}"))?;
        let store = cx.store.clone().ok_or_else(|| ToolError("세션 저장소가 꺼져 있습니다".into()))?;
        let limit = a.limit.unwrap_or(8).clamp(1, 30);
        let current = cx.session_id.clone();
        let hits = tokio::task::spawn_blocking(move || store.search(&a.query, limit, Some(&current)))
            .await
            .map_err(|e| ToolError(e.to_string()))?
            .map_err(|e| ToolError(e.to_string()))?;
        if hits.is_empty() {
            return Ok("일치하는 지난 대화가 없습니다".into());
        }
        Ok(hits
            .iter()
            .map(|h| {
                format!(
                    "- [{}] {} ({}, {}): {}",
                    &h.session_id[..h.session_id.len().min(8)],
                    h.title.as_deref().unwrap_or("(제목 없음)"),
                    h.role,
                    h.created_at.get(..10).unwrap_or(&h.created_at),
                    h.snippet
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
}
