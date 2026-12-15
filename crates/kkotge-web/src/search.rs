//! 웹 검색: API 백엔드 (Tavily, Brave, SearXNG) + 키 없는 내장 메타검색.
//!
//! `search_backend = "auto"` 의 선택 순서: Tavily 키 → Brave 키 → SearXNG 주소 → 내장 메타검색.
//! API 백엔드가 실패(한도 초과·네트워크 오류 등)하면 `builtin_fallback = true` 일 때 내장 메타검색으로 다시 시도한다.

use std::time::Duration;

use futures::future::join_all;
use kkotge_config::{SearchBackend, Secrets, WebConfig};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::engines::{self, Engine};
use crate::{WebEnv, error_chain, strip_tags};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// 결과를 낸 백엔드 또는 엔진 (메타검색이면 `bing, duckduckgo` 처럼 여럿).
    pub source: String,
}

/// 검색 한 번의 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    /// 실제로 답한 백엔드 이름 (`tavily`, `brave`, `searxng`, `builtin`).
    pub backend: String,
    pub results: Vec<SearchResult>,
    /// 실패한 엔진, 대체 경로 사용 등 알릴 것.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Tavily(String),
    Brave(String),
    Searxng(String),
    Builtin(Vec<Engine>),
}

impl Backend {
    pub fn name(&self) -> &'static str {
        match self {
            Backend::Tavily(_) => "tavily",
            Backend::Brave(_) => "brave",
            Backend::Searxng(_) => "searxng",
            Backend::Builtin(_) => "builtin",
        }
    }
}

const SETUP_HELP: &str = "웹 검색 백엔드가 없습니다. 내장 메타검색을 켜거나([web] builtin_engines), \
     TAVILY_API_KEY, BRAVE_SEARCH_API_KEY (환경변수 또는 ~/.kkotge/.env), [web] searxng_url 중 하나를 설정하세요. \
     URL 을 이미 알면 web_fetch 를 쓰세요.";

/// 설정의 `builtin_engines` 를 해석한다. 모르는 이름은 무시한다.
pub fn builtin_engines(cfg: &WebConfig) -> Vec<Engine> {
    let mut out = Vec::new();
    for name in &cfg.builtin_engines {
        match Engine::from_name(name) {
            Some(e) if !out.contains(&e) => out.push(e),
            Some(_) => {}
            None => tracing::warn!("알 수 없는 내장 검색 엔진 `{name}` (가능: duckduckgo, bing, wikipedia)"),
        }
    }
    out
}

pub fn pick_backend(cfg: &WebConfig, secrets: &Secrets) -> Result<Backend, String> {
    let tavily = || secrets.get("TAVILY_API_KEY").map(Backend::Tavily);
    let brave = || secrets.get("BRAVE_SEARCH_API_KEY").map(Backend::Brave);
    let searxng = || cfg.searxng_url.clone().filter(|u| !u.trim().is_empty()).map(Backend::Searxng);
    let builtin = || Some(builtin_engines(cfg)).filter(|e| !e.is_empty()).map(Backend::Builtin);
    let missing = |what: &str| format!("search_backend 가 {what} 인데 필요한 설정이 없습니다. {SETUP_HELP}");
    match cfg.search_backend {
        SearchBackend::Auto => {
            tavily().or_else(brave).or_else(searxng).or_else(builtin).ok_or_else(|| SETUP_HELP.to_string())
        }
        SearchBackend::Tavily => tavily().ok_or_else(|| missing("tavily")),
        SearchBackend::Brave => brave().ok_or_else(|| missing("brave")),
        SearchBackend::Searxng => searxng().ok_or_else(|| missing("searxng")),
        SearchBackend::Builtin => builtin().ok_or_else(|| missing("builtin")),
    }
}

/// 설정에서 고른 검색 백엔드를 사람이 읽을 문장으로 (`doctor` 용).
pub fn describe_backend(cfg: &WebConfig, secrets: &Secrets) -> Result<String, String> {
    pick_backend(cfg, secrets).map(|b| match b {
        Backend::Builtin(engines) => {
            format!("내장 메타검색 ({})", engines.iter().map(|e| e.name()).collect::<Vec<_>>().join(", "))
        }
        other => other.name().to_string(),
    })
}

/// Tavily `POST /search` 응답.
pub fn parse_tavily(v: &Value) -> Vec<SearchResult> {
    api_results(&v["results"], "title", "content", "tavily", false)
}

/// Brave `GET /res/v1/web/search` 응답.
pub fn parse_brave(v: &Value) -> Vec<SearchResult> {
    api_results(&v["web"]["results"], "title", "description", "brave", true)
}

/// SearXNG `GET /search?format=json` 응답.
pub fn parse_searxng(v: &Value) -> Vec<SearchResult> {
    api_results(&v["results"], "title", "content", "searxng", true)
}

fn api_results(arr: &Value, title: &str, snippet: &str, source: &str, html: bool) -> Vec<SearchResult> {
    let clean = |s: &str| if html { strip_tags(s) } else { s.to_string() };
    arr.as_array()
        .into_iter()
        .flatten()
        .map(|r| SearchResult {
            title: clean(r[title].as_str().unwrap_or("")),
            url: r["url"].as_str().unwrap_or("").to_string(),
            snippet: clean(r[snippet].as_str().unwrap_or("")),
            source: source.into(),
        })
        .filter(|r| !r.url.is_empty())
        .collect()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// 모델에게 보여 줄 결과 목록.
pub fn format_results(query: &str, outcome: &SearchOutcome) -> String {
    let SearchOutcome { backend, results, notes } = outcome;
    let mut out = if results.is_empty() {
        format!("\"{query}\" 검색 결과가 없습니다 ({backend}).\n")
    } else {
        format!("\"{query}\" 검색 결과 {}건 ({backend}). 자세한 내용은 web_fetch 로 읽으세요.\n", results.len())
    };
    let show_source = backend == "builtin";
    for (i, r) in results.iter().enumerate() {
        let snippet = truncate_chars(&r.snippet.split_whitespace().collect::<Vec<_>>().join(" "), 400);
        out.push_str(&format!("\n{}. {}\n   {}\n", i + 1, r.title.trim(), r.url));
        if !snippet.is_empty() {
            out.push_str(&format!("   {snippet}\n"));
        }
        if show_source {
            out.push_str(&format!("   [출처: {}]\n", r.source));
        }
    }
    if !notes.is_empty() {
        out.push_str("\n참고:\n");
        for n in notes {
            out.push_str(&format!("- {n}\n"));
        }
    }
    out
}

/// 설정에 따라 검색한다.
pub async fn search(
    env: &WebEnv,
    query: &str,
    count: usize,
    cancel: &CancellationToken,
) -> Result<SearchOutcome, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("검색어가 비어 있습니다".into());
    }
    let count = count.clamp(1, 10);
    let backend = pick_backend(&env.cfg, &env.secrets)?;
    let run = async {
        match &backend {
            Backend::Builtin(engines) => builtin_search(env, engines, query, count).await,
            api => match api_search(env, api, query, count).await {
                Ok(results) => Ok(SearchOutcome { backend: api.name().into(), results, notes: Vec::new() }),
                Err(e) if env.cfg.builtin_fallback && !builtin_engines(&env.cfg).is_empty() => {
                    let mut out = builtin_search(env, &builtin_engines(&env.cfg), query, count).await?;
                    out.notes.insert(0, format!("{e} → 내장 메타검색으로 대신 검색했습니다"));
                    Ok(out)
                }
                Err(e) => Err(e),
            },
        }
    };
    tokio::select! {
        _ = cancel.cancelled() => Err("중단됨".into()),
        r = run => r,
    }
}

async fn api_search(env: &WebEnv, backend: &Backend, query: &str, count: usize) -> Result<Vec<SearchResult>, String> {
    let client = env.api_client()?;
    let name = backend.name();
    let req = match backend {
        Backend::Tavily(key) => client
            .post("https://api.tavily.com/search")
            .bearer_auth(key)
            .json(&json!({"query": query, "max_results": count, "search_depth": "basic"})),
        Backend::Brave(key) => {
            let mut u = Url::parse("https://api.search.brave.com/res/v1/web/search").expect("static url");
            u.query_pairs_mut().append_pair("q", query).append_pair("count", &count.to_string());
            client.get(u).header("Accept", "application/json").header("X-Subscription-Token", key)
        }
        Backend::Searxng(base) => {
            let mut u = Url::parse(base.trim_end_matches('/'))
                .and_then(|b| b.join(&format!("{}/search", b.path().trim_end_matches('/'))))
                .map_err(|e| format!("searxng_url 이 올바르지 않습니다: {e}"))?;
            u.query_pairs_mut().append_pair("q", query).append_pair("format", "json");
            client.get(u).header("Accept", "application/json")
        }
        Backend::Builtin(_) => unreachable!("api_search 는 API 백엔드에만 쓴다"),
    };
    let resp = req.send().await.map_err(|e| format!("검색 요청 실패 ({name}): {}", error_chain(&e)))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("검색 응답을 읽지 못했습니다 ({name}): {e}"))?;
    if !status.is_success() {
        let hint = match status.as_u16() {
            401 | 403 => " (API 키를 확인하세요)",
            429 => " (요청 한도 초과)",
            _ => "",
        };
        return Err(format!("검색 API 오류 {status}{hint} ({name}): {}", truncate_chars(&text, 300)));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("검색 응답이 JSON 이 아닙니다 ({name}): {e}"))?;
    let mut results = match backend {
        Backend::Tavily(_) => parse_tavily(&v),
        Backend::Brave(_) => parse_brave(&v),
        Backend::Searxng(_) => parse_searxng(&v),
        Backend::Builtin(_) => unreachable!(),
    };
    results.truncate(count);
    Ok(results)
}

/// 엔진들에 동시에 묻고 RRF 로 합친다. 일부 엔진이 실패해도 하나라도 답하면 성공.
async fn builtin_search(env: &WebEnv, engines: &[Engine], query: &str, count: usize) -> Result<SearchOutcome, String> {
    let per_engine = Duration::from_secs(env.cfg.builtin_engine_timeout_secs.max(1));
    let calls = engines.iter().map(|&e| async move {
        let r = tokio::time::timeout(per_engine, engines::query(env, e, query, count.max(8))).await;
        (e, r.unwrap_or_else(|_| Err(format!("{e}: {}초 안에 답하지 않음", per_engine.as_secs()))))
    });
    let mut lists = Vec::new();
    let mut notes = Vec::new();
    for (engine, r) in join_all(calls).await {
        match r {
            Ok(list) if list.is_empty() => notes.push(format!("{engine}: 결과 없음")),
            Ok(list) => lists.push(list),
            Err(e) => notes.push(e),
        }
    }
    if lists.is_empty() {
        let detail = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join("; ")) };
        return Err(format!(
            "내장 메타검색의 모든 엔진이 결과를 주지 못했습니다{detail}. 잠시 뒤 다시 시도하거나 검색 API 키를 설정하세요."
        ));
    }
    Ok(SearchOutcome { backend: "builtin".into(), results: engines::merge_rrf(&lists, count), notes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn secrets(pairs: &[(&str, &str)]) -> Secrets {
        Secrets::from_map(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
    }

    #[test]
    fn backend_selection() {
        let mut cfg = WebConfig { search_backend: SearchBackend::Searxng, ..Default::default() };
        assert!(pick_backend(&cfg, &secrets(&[])).is_err());
        cfg.searxng_url = Some("http://localhost:8888".into());
        assert_eq!(pick_backend(&cfg, &secrets(&[])).unwrap(), Backend::Searxng("http://localhost:8888".into()));
        cfg.search_backend = SearchBackend::Brave;
        if std::env::var("BRAVE_SEARCH_API_KEY").is_err() {
            assert_eq!(
                pick_backend(&cfg, &secrets(&[("BRAVE_SEARCH_API_KEY", "b")])).unwrap(),
                Backend::Brave("b".into())
            );
        }
        cfg.search_backend = SearchBackend::Builtin;
        assert_eq!(pick_backend(&cfg, &secrets(&[])).unwrap(), Backend::Builtin(Engine::ALL.to_vec()));
        cfg.builtin_engines = vec!["bing".into(), "google".into(), "BING".into()];
        assert_eq!(builtin_engines(&cfg), vec![Engine::Bing]);
        cfg.builtin_engines.clear();
        assert!(pick_backend(&cfg, &secrets(&[])).is_err());
    }

    #[test]
    fn auto_falls_back_to_builtin_without_keys() {
        if std::env::var("TAVILY_API_KEY").is_ok() || std::env::var("BRAVE_SEARCH_API_KEY").is_ok() {
            return; // 실행 환경에 진짜 키가 있으면 검사할 수 없다.
        }
        let cfg = WebConfig::default();
        assert!(matches!(pick_backend(&cfg, &secrets(&[])).unwrap(), Backend::Builtin(_)));
        assert!(describe_backend(&cfg, &secrets(&[])).unwrap().starts_with("내장 메타검색"));
    }

    #[test]
    fn parses_backend_responses() {
        let brave = json!({"web": {"results": [{"title": "<strong>Rust</strong>", "url": "https://rust-lang.org", "description": "A <strong>fast</strong> language &amp; more"}]}});
        assert_eq!(
            parse_brave(&brave),
            vec![SearchResult {
                title: "Rust".into(),
                url: "https://rust-lang.org".into(),
                snippet: "A fast language & more".into(),
                source: "brave".into(),
            }]
        );
        let tavily =
            json!({"results": [{"title": "T", "url": "https://t.example", "content": "c"}, {"title": "no url"}]});
        assert_eq!(parse_tavily(&tavily).len(), 1);
        let searx = json!({"results": [{"title": "S", "url": "https://s.example", "content": "s"}]});
        let outcome = SearchOutcome { backend: "searxng".into(), results: parse_searxng(&searx), notes: vec![] };
        let out = format_results("q", &outcome);
        assert!(out.contains("1. S") && out.contains("https://s.example") && !out.contains("출처"));
    }

    #[test]
    fn builtin_format_shows_sources_and_notes() {
        let outcome = SearchOutcome {
            backend: "builtin".into(),
            results: vec![SearchResult {
                title: "T".into(),
                url: "https://t.example".into(),
                snippet: String::new(),
                source: "bing, duckduckgo".into(),
            }],
            notes: vec!["wikipedia: 요청이 너무 많다고 거절됨 (429)".into()],
        };
        let out = format_results("q", &outcome);
        assert!(out.contains("[출처: bing, duckduckgo]"));
        assert!(out.contains("참고:\n- wikipedia"));
    }
}
