//! 문서 크롤 검색 도구: doc_search, doc_index.
//!
//! 색인과 출처 목록은 `~/.kkotge/docs/` 에 있다 ([`kkotge_docs::Library`]). CLI 의 `kkotge docs` 와 같은 저장소를 쓴다.

use std::time::Duration;

use async_trait::async_trait;
use kkotge_core::ToolSpec;
use kkotge_docs::{Library, Source};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolResult};

/// 에이전트가 한 번에 크롤링할 수 있는 최대 페이지 수.
const AGENT_MAX_PAGES: usize = 500;
/// 요청 사이 기본 간격.
pub const CRAWL_DELAY: Duration = Duration::from_millis(200);

fn library(cx: &ToolContext) -> Library {
    Library::new(cx.home.docs_dir())
}

fn err(e: impl std::fmt::Display) -> ToolError {
    ToolError(e.to_string())
}

// ---------------------------------------------------------------- doc_search

pub struct DocSearch;

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for DocSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "doc_search".into(),
            description: "미리 크롤링해 둔 문서 사이트(라이브러리 문서, 사내 위키 등)의 로컬 색인을 검색한다. \
                인터넷 검색 없이 빠르고, 결과의 URL 은 web_fetch 로 전문을 읽을 수 있다. \
                색인된 출처가 없으면 doc_index 로 먼저 추가한다."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "source": {"type": "string", "description": "출처 이름으로 좁히기 (생략하면 전체)"},
                    "limit": {"type": "integer", "description": "기본 8, 최대 30"}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "docs"
    }
    fn read_only(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        args["query"].as_str().unwrap_or("?").to_string()
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: SearchArgs = serde_json::from_value(args).map_err(|e| err(format!("인자 오류: {e}")))?;
        let lib = library(cx);
        let limit = a.limit.unwrap_or(8).clamp(1, 30);
        tokio::task::spawn_blocking(move || search_text(&lib, &a.query, a.source.as_deref(), limit))
            .await
            .map_err(err)?
    }
}

/// 검색 결과를 사람이 읽을 문자열로 (CLI 와 공용).
pub fn search_text(lib: &Library, query: &str, source: Option<&str>, limit: usize) -> ToolResult {
    let sources = lib.sources().map_err(err)?;
    if sources.is_empty() {
        return Ok("색인된 문서 출처가 없습니다. doc_index (또는 `kkotge docs add`) 로 먼저 추가하세요".into());
    }
    if let Some(s) = source
        && !sources.iter().any(|x| x.name == s)
    {
        let names: Vec<&str> = sources.iter().map(|x| x.name.as_str()).collect();
        return Err(err(format!("출처 `{s}` 가 없습니다. 등록된 출처: {}", names.join(", "))));
    }
    let hits = lib.index().map_err(err)?.search(query, source, limit).map_err(err)?;
    if hits.is_empty() {
        return Ok(format!("`{query}` 와 일치하는 문서가 없습니다"));
    }
    Ok(hits
        .iter()
        .enumerate()
        .map(|(i, h)| {
            format!("{}. {} [{}]\n   {}\n   {}", i + 1, h.title, h.source, h.url, h.snippet.replace('\n', " "))
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

// ---------------------------------------------------------------- doc_index

pub struct DocIndex;

#[derive(Deserialize)]
struct IndexArgs {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    max_pages: Option<usize>,
}

#[async_trait]
impl Tool for DocIndex {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "doc_index".into(),
            description: "문서 사이트를 크롤링해 doc_search 용 로컬 색인을 만든다. \
                action=list: 등록된 출처 보기. action=add: name 과 url 로 등록하고 바로 크롤링 \
                (url 의 디렉터리 아래만 따라가며 robots.txt 를 지킨다). action=update: name 출처를 다시 크롤링. \
                action=remove: name 출처 삭제. 크롤링은 페이지 수에 따라 몇 분 걸릴 수 있다."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "add", "update", "remove"], "description": "기본 list"},
                    "name": {"type": "string", "description": "출처 이름 (영문·숫자·-·_)"},
                    "url": {"type": "string", "description": "add: 크롤링 시작 URL"},
                    "prefix": {"type": "string", "description": "add: 따라갈 경로 접두어 (기본: url 의 디렉터리)"},
                    "max_pages": {"type": "integer", "description": "add: 최대 페이지 수 (기본 300, 최대 500)"}
                },
                "additionalProperties": false
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "docs"
    }
    fn read_only(&self) -> bool {
        false
    }
    fn summarize(&self, args: &Value) -> String {
        let action = args["action"].as_str().unwrap_or("list");
        match args["name"].as_str() {
            Some(n) => format!("{action} {n}"),
            None => action.to_string(),
        }
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: IndexArgs = serde_json::from_value(args).map_err(|e| err(format!("인자 오류: {e}")))?;
        let lib = library(cx);
        let need_name = || a.name.clone().ok_or_else(|| err("name 이 필요합니다"));
        match a.action.as_deref().unwrap_or("list") {
            "list" => list_text(&lib),
            "remove" => {
                let name = need_name()?;
                tokio::task::spawn_blocking(move || lib.remove(&name).map(|_| format!("`{name}` 를 지웠습니다")))
                    .await
                    .map_err(err)?
                    .map_err(err)
            }
            "add" => {
                let name = need_name()?;
                let url = a.url.clone().ok_or_else(|| err("add 에는 url 이 필요합니다"))?;
                let mut src = Source::new(&name, &url).map_err(err)?;
                src.prefix = a.prefix.clone();
                src.max_pages = a.max_pages.unwrap_or(src.max_pages).clamp(1, AGENT_MAX_PAGES);
                let parsed = url::Url::parse(&src.url).map_err(err)?;
                kkotge_web::safety::check_url(&parsed, cx.web.cfg.allow_private_hosts).map_err(err)?;
                lib.upsert(src).map_err(err)?;
                update(&lib, cx, &name).await
            }
            "update" => {
                let name = need_name()?;
                update(&lib, cx, &name).await
            }
            other => Err(err(format!("알 수 없는 action `{other}` (list, add, update, remove)"))),
        }
    }
}

async fn update(lib: &Library, cx: &ToolContext, name: &str) -> ToolResult {
    let report = lib.update(&cx.web, name, &cx.cancel, CRAWL_DELAY, &|_| {}).await.map_err(err)?;
    Ok(format!(
        "`{name}`: {}개 페이지 색인 완료 (실패 {}, robots.txt 로 건너뜀 {}{})",
        report.pages.len(),
        report.failed,
        report.skipped_by_robots,
        if report.cancelled { ", 중단되어 일부만" } else { "" }
    ))
}

/// 등록된 출처 목록 (CLI 와 공용).
pub fn list_text(lib: &Library) -> ToolResult {
    let sources = lib.sources().map_err(err)?;
    if sources.is_empty() {
        return Ok("등록된 문서 출처가 없습니다".into());
    }
    Ok(sources
        .iter()
        .map(|s| {
            format!(
                "- {} : {} (페이지 {}, 마지막 크롤 {})",
                s.name,
                s.url,
                s.pages,
                s.last_crawled.as_deref().unwrap_or("없음")
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::context;
    use kkotge_docs::Page;

    #[tokio::test]
    async fn search_and_list() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let out = DocSearch.call(json!({"query": "x"}), &cx).await.unwrap();
        assert!(out.contains("doc_index"));

        let lib = library(&cx);
        lib.upsert(Source::new("rs", "https://doc.rust-lang.org/book/").unwrap()).unwrap();
        lib.index()
            .unwrap()
            .replace_source(
                "rs",
                &[Page {
                    url: "https://doc.rust-lang.org/book/ch04.html".into(),
                    title: "소유권 이해하기".into(),
                    text: "Rust 의 소유권은 메모리를 안전하게 관리하는 규칙이다.".into(),
                }],
            )
            .unwrap();
        let out = DocSearch.call(json!({"query": "소유권", "source": "rs"}), &cx).await.unwrap();
        assert!(out.contains("소유권 이해하기") && out.contains("ch04.html"), "{out}");
        assert!(DocSearch.call(json!({"query": "x", "source": "nope"}), &cx).await.is_err());

        let out = DocIndex.call(json!({}), &cx).await.unwrap();
        assert!(out.contains("rs : https://doc.rust-lang.org/book/"));
        DocIndex.call(json!({"action": "remove", "name": "rs"}), &cx).await.unwrap();
        assert!(DocIndex.call(json!({}), &cx).await.unwrap().contains("없습니다"));
    }

    #[tokio::test]
    async fn add_rejects_blocked_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let e = DocIndex
            .call(json!({"action": "add", "name": "meta", "url": "http://169.254.169.254/latest/"}), &cx)
            .await
            .unwrap_err();
        assert!(!e.0.is_empty());
        assert!(library(&cx).sources().unwrap().is_empty());
    }
}
