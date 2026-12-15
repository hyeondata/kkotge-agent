//! 안전한 URL 가져오기.

use tokio_util::sync::CancellationToken;
use url::Url;

use crate::html::{PageText, extract_links, html_to_text, looks_like_html};
use crate::{WebEnv, error_chain, safety};

/// 가져온 결과. HTTP 오류 상태도 `Ok` 로 돌려주고 판단은 호출자가 한다.
#[derive(Debug)]
pub struct Fetched {
    pub final_url: Url,
    pub status: u16,
    pub content_type: String,
    pub page: PageText,
    /// HTML 이면 본문의 링크 (절대 URL). 크롤러가 쓴다.
    pub links: Vec<Url>,
    /// `fetch_max_bytes` 에서 잘렸는지.
    pub truncated: bool,
}

impl Fetched {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// 텍스트로 읽을 수 있는 Content-Type 인지.
fn is_text_type(ctype: &str) -> bool {
    ctype.starts_with("text/")
        || ["json", "xml", "javascript", "yaml", "csv", "toml", "markdown"].iter().any(|t| ctype.contains(t))
}

/// URL 하나를 가져와 텍스트로 바꾼다. 텍스트가 아닌 형식(이미지 등)은 오류.
pub async fn fetch(env: &WebEnv, raw_url: &str, cancel: &CancellationToken) -> Result<Fetched, String> {
    let url = Url::parse(raw_url.trim()).map_err(|e| format!("URL 을 해석할 수 없습니다: {e}"))?;
    safety::check_url(&url, env.cfg.allow_private_hosts)?;
    let client = env.fetch_client()?;
    let send = client
        .get(url)
        .header("Accept", "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5")
        .send();
    let mut resp = tokio::select! {
        _ = cancel.cancelled() => return Err("중단됨".into()),
        r = send => r.map_err(|e| format!("요청 실패: {}", error_chain(&e)))?,
    };
    let status = resp.status().as_u16();
    let final_url = resp.url().clone();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let max = env.cfg.fetch_max_bytes;
    let mut body = Vec::new();
    let mut truncated = false;
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err("중단됨".into()),
            c = resp.chunk() => c.map_err(|e| format!("본문을 읽다 실패: {}", error_chain(&e)))?,
        };
        let Some(chunk) = chunk else { break };
        let room = max.saturating_sub(body.len());
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }

    let is_html = content_type.contains("html") || (content_type.is_empty() && looks_like_html(&body));
    if !is_html && !content_type.is_empty() && !is_text_type(&content_type) {
        return Err(format!(
            "텍스트가 아닌 형식이라 읽지 않았습니다 (Content-Type: {content_type}, {} 바이트)",
            body.len()
        ));
    }
    let decoded = String::from_utf8_lossy(&body);
    let (page, links) = if is_html {
        (html_to_text(&decoded), extract_links(&decoded, &final_url))
    } else {
        (PageText { title: None, text: decoded.trim().to_string() }, Vec::new())
    };
    Ok(Fetched { final_url, status, content_type, page, links, truncated })
}
