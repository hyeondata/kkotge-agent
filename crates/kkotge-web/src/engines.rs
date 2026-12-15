//! 내장 메타검색이 묻는 검색 엔진들.
//!
//! API 키 없이 공개 검색 결과 페이지(또는 공개 API)를 읽는다. 엔진 쪽 HTML 이 바뀌거나,
//! 접속 IP 가 봇으로 분류되면(데이터센터 IP 에서 흔함) 그 엔진만 실패하고 나머지 결과로 답한다.
//!
//! | 엔진 | 방식 | 비고 |
//! |---|---|---|
//! | DuckDuckGo | `html.duckduckgo.com/html` 결과 페이지 | 봇 확인 페이지(anomaly)를 감지해 실패로 처리 |
//! | Bing | `www.bing.com/search` 결과 페이지 | 추적 링크(`/ck/a?...&u=a1<base64>`)를 원래 URL 로 복원 |
//! | Wikipedia | MediaWiki 검색 API (공식) | 한글 검색어면 ko, 아니면 en 위키 |

use std::collections::HashMap;
use std::fmt;

use base64::Engine as _;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use url::Url;

use crate::search::SearchResult;
use crate::{USER_AGENT, WebEnv, error_chain, has_hangul};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Engine {
    DuckDuckGo,
    Bing,
    Wikipedia,
}

impl Engine {
    pub const ALL: [Engine; 3] = [Engine::DuckDuckGo, Engine::Bing, Engine::Wikipedia];

    pub fn name(self) -> &'static str {
        match self {
            Engine::DuckDuckGo => "duckduckgo",
            Engine::Bing => "bing",
            Engine::Wikipedia => "wikipedia",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.name().eq_ignore_ascii_case(s.trim()))
    }
}

impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

fn text_of(el: ElementRef<'_>) -> String {
    el.text().collect::<Vec<_>>().join("").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn accept_language(query: &str) -> &'static str {
    if has_hangul(query) { "ko-KR,ko;q=0.9,en;q=0.8" } else { "en-US,en;q=0.9" }
}

/// 엔진 하나에 묻는다.
pub async fn query(env: &WebEnv, engine: Engine, q: &str, count: usize) -> Result<Vec<SearchResult>, String> {
    let fail = |e: reqwest::Error| format!("{engine}: {}", error_chain(&e));
    let status_err = |s: reqwest::StatusCode| match s.as_u16() {
        429 => format!("{engine}: 요청이 너무 많다고 거절됨 (429)"),
        403 => format!("{engine}: 접근 거절 (403, 봇으로 분류됐을 수 있음)"),
        _ => format!("{engine}: HTTP {s}"),
    };
    match engine {
        Engine::DuckDuckGo => {
            let mut u = Url::parse("https://html.duckduckgo.com/html/").expect("static url");
            u.query_pairs_mut().append_pair("q", q).append_pair("kl", if has_hangul(q) { "kr-kr" } else { "wt-wt" });
            let resp =
                env.engine_client()?.get(u).header("Accept-Language", accept_language(q)).send().await.map_err(fail)?;
            let status = resp.status();
            let body = resp.text().await.map_err(fail)?;
            // DuckDuckGo 는 봇 확인 페이지를 202 로 돌려준다.
            if !status.is_success() && status.as_u16() != 202 {
                return Err(status_err(status));
            }
            parse_duckduckgo(&body).map(|mut r| {
                r.truncate(count);
                r
            })
        }
        Engine::Bing => {
            let mut u = Url::parse("https://www.bing.com/search").expect("static url");
            u.query_pairs_mut().append_pair("q", q).append_pair("count", &count.clamp(1, 20).to_string());
            let resp =
                env.engine_client()?.get(u).header("Accept-Language", accept_language(q)).send().await.map_err(fail)?;
            let status = resp.status();
            if !status.is_success() {
                return Err(status_err(status));
            }
            let mut r = parse_bing(&resp.text().await.map_err(fail)?);
            r.truncate(count);
            Ok(r)
        }
        Engine::Wikipedia => {
            let lang = if has_hangul(q) { "ko" } else { "en" };
            let mut u = Url::parse(&format!("https://{lang}.wikipedia.org/w/api.php")).expect("static url");
            u.query_pairs_mut()
                .append_pair("action", "query")
                .append_pair("list", "search")
                .append_pair("srsearch", q)
                .append_pair("srlimit", &count.clamp(1, 10).to_string())
                .append_pair("format", "json")
                .append_pair("utf8", "1");
            // Wikimedia 정책: 자신을 밝히는 User-Agent 를 써야 한다.
            let resp = env.engine_client()?.get(u).header("User-Agent", USER_AGENT).send().await.map_err(fail)?;
            let status = resp.status();
            if !status.is_success() {
                return Err(status_err(status));
            }
            let v: Value = resp.json().await.map_err(fail)?;
            Ok(parse_wikipedia(&v, lang))
        }
    }
}

/// DuckDuckGo HTML 결과. 봇 확인 페이지면 오류.
pub fn parse_duckduckgo(html: &str) -> Result<Vec<SearchResult>, String> {
    if html.contains("anomaly-modal") || html.contains("challenge-form") || html.contains("anomaly.js") {
        return Err("duckduckgo: 봇 확인 페이지가 돌아옴 (이 IP 에서 잠시 차단됨)".into());
    }
    let doc = Html::parse_document(html);
    let (result, title, snippet) = (sel("div.result"), sel("a.result__a"), sel(".result__snippet"));
    let mut out = Vec::new();
    for r in doc.select(&result) {
        let classes = r.value().attr("class").unwrap_or("");
        if classes.contains("result--ad") {
            continue;
        }
        let Some(a) = r.select(&title).next() else { continue };
        let Some(url) = a.value().attr("href").and_then(decode_duckduckgo_url) else { continue };
        out.push(SearchResult {
            title: text_of(a),
            url,
            snippet: r.select(&snippet).next().map(text_of).unwrap_or_default(),
            source: "duckduckgo".into(),
        });
    }
    Ok(out)
}

/// `//duckduckgo.com/l/?uddg=<인코딩된 URL>&rut=...` → 원래 URL. 광고 링크(`y.js`)는 버린다.
pub fn decode_duckduckgo_url(href: &str) -> Option<String> {
    let abs = if href.starts_with("//") { format!("https:{href}") } else { href.to_string() };
    let u = Url::parse(&abs).ok()?;
    if u.domain().is_some_and(|d| d.ends_with("duckduckgo.com")) {
        if u.path().contains("y.js") {
            return None;
        }
        return u.query_pairs().find(|(k, _)| k == "uddg").map(|(_, v)| v.into_owned());
    }
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

/// Bing HTML 결과 (`li.b_algo`). 광고(`li.b_ad`)는 셀렉터에 걸리지 않는다.
pub fn parse_bing(html: &str) -> Vec<SearchResult> {
    let doc = Html::parse_document(html);
    let (item, link, caption, para) = (sel("li.b_algo"), sel("h2 a"), sel(".b_caption p"), sel("p"));
    let mut out = Vec::new();
    for li in doc.select(&item) {
        let Some(a) = li.select(&link).next() else { continue };
        let Some(url) = a.value().attr("href").and_then(decode_bing_url) else { continue };
        let snippet = li.select(&caption).next().or_else(|| li.select(&para).next()).map(text_of).unwrap_or_default();
        // 스니펫 끝의 "더 보기" 링크 글자를 뗀다.
        let snippet = ["Read more", "자세히 보기", "더 보기"]
            .iter()
            .fold(snippet, |s, tail| s.strip_suffix(tail).map(|x| x.trim_end().to_string()).unwrap_or(s));
        out.push(SearchResult { title: text_of(a), url, snippet, source: "bing".into() });
    }
    out
}

/// Bing 추적 링크 `https://www.bing.com/ck/a?...&u=a1<base64url>` → 원래 URL.
pub fn decode_bing_url(href: &str) -> Option<String> {
    let u = Url::parse(href).ok()?;
    if u.domain().is_some_and(|d| d.ends_with("bing.com")) && u.path().starts_with("/ck/") {
        let encoded = u.query_pairs().find(|(k, _)| k == "u")?.1.into_owned();
        let b64 = encoded.strip_prefix("a1").unwrap_or(&encoded);
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64.trim_end_matches('=')).ok()?;
        let target = String::from_utf8(bytes).ok()?;
        return Url::parse(&target).ok().filter(|t| matches!(t.scheme(), "http" | "https")).map(|t| t.to_string());
    }
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

/// MediaWiki `list=search` 응답.
pub fn parse_wikipedia(v: &Value, lang: &str) -> Vec<SearchResult> {
    v["query"]["search"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let title = r["title"].as_str()?.to_string();
            let mut url = Url::parse(&format!("https://{lang}.wikipedia.org/wiki/")).ok()?;
            url.path_segments_mut().ok()?.pop_if_empty().push(&title.replace(' ', "_"));
            Some(SearchResult {
                snippet: crate::strip_tags(r["snippet"].as_str().unwrap_or("")),
                url: url.to_string(),
                title,
                source: "wikipedia".into(),
            })
        })
        .collect()
}

/// 중복 판단용 URL 정규화: 스킴·`www.`·끝 슬래시·프래그먼트·추적 파라미터 무시.
pub fn normalize_url(raw: &str) -> String {
    let Ok(mut u) = Url::parse(raw) else { return raw.to_string() };
    u.set_fragment(None);
    let kept: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !k.starts_with("utm_") && k != "ref" && k != "fbclid" && k != "gclid")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        u.set_query(None);
    } else {
        u.query_pairs_mut().clear().extend_pairs(kept);
    }
    let host = u.host_str().unwrap_or("").trim_start_matches("www.").to_ascii_lowercase();
    let path = u.path().trim_end_matches('/');
    match u.query() {
        Some(q) => format!("{host}{path}?{q}"),
        None => format!("{host}{path}"),
    }
}

/// Reciprocal Rank Fusion (k = 60): 여러 엔진에서 상위에 나온 결과일수록 앞으로.
/// 같은 URL 은 합치고 출처를 `bing, duckduckgo` 처럼 모은다. 스니펫은 가장 긴 것을 쓴다.
pub fn merge_rrf(lists: &[Vec<SearchResult>], count: usize) -> Vec<SearchResult> {
    const K: f64 = 60.0;
    let mut merged: Vec<(f64, SearchResult, Vec<String>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for list in lists {
        for (rank, r) in list.iter().enumerate() {
            let score = 1.0 / (K + rank as f64 + 1.0);
            let key = normalize_url(&r.url);
            match index.get(&key) {
                Some(&i) => {
                    let (s, best, sources) = &mut merged[i];
                    *s += score;
                    if r.snippet.chars().count() > best.snippet.chars().count() {
                        best.snippet = r.snippet.clone();
                    }
                    if best.title.is_empty() {
                        best.title = r.title.clone();
                    }
                    if !sources.contains(&r.source) {
                        sources.push(r.source.clone());
                    }
                }
                None => {
                    index.insert(key, merged.len());
                    merged.push((score, r.clone(), vec![r.source.clone()]));
                }
            }
        }
    }
    // 점수가 같으면 먼저 나온 것 (안정 정렬).
    merged.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    merged
        .into_iter()
        .take(count)
        .map(|(_, mut r, mut sources)| {
            sources.sort();
            r.source = sources.join(", ");
            r
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DDG: &str = r#"<html><body><div class="serp__results">
      <div class="result results_links results_links_deep result--ad"><div class="links_main">
        <h2 class="result__title"><a class="result__a" href="https://duckduckgo.com/y.js?ad_domain=x">광고</a></h2></div></div>
      <div class="result results_links results_links_deep web-result"><div class="links_main links_deep result__body">
        <h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Ftokio.rs%2Ftokio%2Ftutorial&amp;rut=abc">Tutorial | <b>Tokio</b></a></h2>
        <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Ftokio.rs%2F">Tokio is an <b>asynchronous</b> runtime</a>
      </div></div>
      <div class="result results_links web-result"><div class="links_main">
        <h2 class="result__title"><a class="result__a" href="https://docs.rs/tokio">tokio - Rust</a></h2>
      </div></div>
    </div></body></html>"#;

    #[test]
    fn duckduckgo_results_and_ads() {
        let r = parse_duckduckgo(DDG).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].title, "Tutorial | Tokio");
        assert_eq!(r[0].url, "https://tokio.rs/tokio/tutorial");
        assert_eq!(r[0].snippet, "Tokio is an asynchronous runtime");
        assert_eq!(r[1].url, "https://docs.rs/tokio");
    }

    #[test]
    fn duckduckgo_bot_check_is_an_error() {
        let page = r#"<html><body><div class="anomaly-modal__title">Unfortunately, bots use DuckDuckGo too.</div><form id="challenge-form"></form></body></html>"#;
        assert!(parse_duckduckgo(page).unwrap_err().contains("봇 확인"));
    }

    #[test]
    fn bing_results_from_real_page() {
        // 2026-12-15 에 받은 실제 Bing 결과 페이지에서 결과 3개만 남긴 것.
        let r = parse_bing(include_str!("../testdata/bing.html"));
        assert_eq!(r.len(), 3, "{r:?}");
        assert_eq!(r[0].title, "Rust Programming Language");
        assert_eq!(r[0].url, "https://rust-lang.org/");
        assert!(r[0].snippet.starts_with("Rust in production"));
        assert!(!r[0].snippet.ends_with("Read more"), "{}", r[0].snippet);
        assert_eq!(r[2].url, "https://en.wikipedia.org/wiki/Rust_(programming_language)");
        assert!(r.iter().all(|x| !x.url.contains("bing.com")));
    }

    #[test]
    fn bing_url_decoding() {
        let href = "https://www.bing.com/ck/a?!&&p=abc&u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw&ntb=1";
        assert_eq!(decode_bing_url(href).as_deref(), Some("https://rust-lang.org/"));
        assert_eq!(decode_bing_url("https://example.com/x").as_deref(), Some("https://example.com/x"));
        assert_eq!(decode_bing_url("https://www.bing.com/ck/a?u=a1amF2YXNjcmlwdDphbGVydCgxKQ"), None); // javascript:
    }

    #[test]
    fn wikipedia_results() {
        let v = serde_json::json!({"query": {"search": [
            {"title": "러스트 (프로그래밍 언어)", "snippet": "<span class=\"searchmatch\">러스트</span>는 언어"}
        ]}});
        let r = parse_wikipedia(&v, "ko");
        assert_eq!(
            r[0].url,
            "https://ko.wikipedia.org/wiki/%EB%9F%AC%EC%8A%A4%ED%8A%B8_(%ED%94%84%EB%A1%9C%EA%B7%B8%EB%9E%98%EB%B0%8D_%EC%96%B8%EC%96%B4)"
        );
        assert_eq!(r[0].snippet, "러스트는 언어");
    }

    #[test]
    fn urls_normalize_for_dedup() {
        assert_eq!(normalize_url("https://www.Rust-Lang.org/"), "rust-lang.org");
        assert_eq!(normalize_url("http://rust-lang.org/learn/?utm_source=x#top"), "rust-lang.org/learn");
        assert_eq!(normalize_url("https://a.com/s?q=1&utm_medium=y"), "a.com/s?q=1");
    }

    #[test]
    fn rrf_merges_and_ranks_agreement_first() {
        let r = |url: &str, src: &str, snippet: &str| SearchResult {
            title: url.into(),
            url: url.into(),
            snippet: snippet.into(),
            source: src.into(),
        };
        let bing =
            vec![r("https://a.com/", "bing", "짧음"), r("https://b.com/", "bing", ""), r("https://c.com/", "bing", "")];
        let ddg = vec![r("https://c.com", "duckduckgo", ""), r("https://www.a.com", "duckduckgo", "더 긴 스니펫")];
        let merged = merge_rrf(&[bing, ddg], 10);
        let urls: Vec<&str> = merged.iter().map(|m| m.url.as_str()).collect();
        assert_eq!(urls, vec!["https://a.com/", "https://c.com/", "https://b.com/"]);
        assert_eq!(merged[0].source, "bing, duckduckgo");
        assert_eq!(merged[0].snippet, "더 긴 스니펫");
        assert_eq!(merge_rrf(&[], 5).len(), 0);
    }

    #[test]
    fn engine_names_round_trip() {
        for e in Engine::ALL {
            assert_eq!(Engine::from_name(e.name()), Some(e));
        }
        assert_eq!(Engine::from_name("Bing"), Some(Engine::Bing));
        assert_eq!(Engine::from_name("google"), None);
    }
}
