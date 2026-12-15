//! HTML → 읽기 좋은 텍스트, 링크 추출.

use url::Url;

#[derive(Debug, PartialEq, Eq)]
pub struct PageText {
    pub title: Option<String>,
    pub text: String,
}

/// HTML 을 읽기 좋은 텍스트로 (링크는 각주 번호로).
pub fn html_to_text(html: &str) -> PageText {
    let title = regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>")
        .ok()
        .and_then(|re| re.captures(html))
        .map(|c| decode_entities(c[1].trim()))
        .filter(|t| !t.is_empty());
    // script/style 은 html2text 가 무시하지만, 큰 인라인 스크립트는 미리 지워 파싱 비용을 줄인다.
    let cleaned = regex::Regex::new(r"(?is)<(script|style|noscript|svg)\b.*?</(script|style|noscript|svg)>")
        .map(|re| re.replace_all(html, "").into_owned())
        .unwrap_or_else(|_| html.to_string());
    let text =
        html2text::config::plain().string_from_read(cleaned.as_bytes(), 100).unwrap_or_else(|_| strip_tags(&cleaned));
    PageText { title, text: collapse_blank_lines(&text) }
}

fn decode_entities(s: &str) -> String {
    html2text::config::plain()
        .string_from_read(s.as_bytes(), 10_000)
        .map(|t| t.trim().to_string())
        .unwrap_or_else(|_| s.to_string())
}

/// 태그만 지운다 (검색 결과 스니펫의 `<strong>` 등).
pub fn strip_tags(s: &str) -> String {
    let re = regex::Regex::new(r"<[^>]*>").expect("static regex");
    let no_tags = re.replace_all(s, "");
    no_tags
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

/// `offset` 부터 `max` 자를 잘라 내고, 남은 양을 알려 주는 꼬리말을 붙인다.
pub fn page_window(text: &str, offset: usize, max: usize) -> String {
    let total = text.chars().count();
    if offset >= total && total > 0 {
        return format!("(offset {offset} 은 전체 길이 {total}자를 넘습니다)");
    }
    let chunk: String = text.chars().skip(offset).take(max).collect();
    let end = offset + chunk.chars().count();
    if end < total {
        format!("{chunk}\n\n[전체 {total}자 중 {offset}–{end}자를 보여 줌. 이어 읽으려면 offset={end}]")
    } else if offset > 0 {
        format!("{chunk}\n\n[전체 {total}자 중 {offset}–{end}자, 끝]")
    } else {
        chunk
    }
}

/// 본문이 HTML 처럼 보이는지 (Content-Type 이 없을 때).
pub fn looks_like_html(body: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
    head.contains("<!doctype html") || head.contains("<html")
}

/// `<a href>` 를 `base` 기준 절대 URL 로 모은다 (http/https 만, 프래그먼트 제거, 중복 제거, 등장 순서 유지).
pub fn extract_links(html: &str, base: &Url) -> Vec<Url> {
    let doc = scraper::Html::parse_document(html);
    let sel = scraper::Selector::parse("a[href]").expect("static selector");
    // <base href> 가 있으면 그것을 기준으로.
    let base = scraper::Selector::parse("base[href]")
        .ok()
        .and_then(|s| doc.select(&s).next())
        .and_then(|b| b.value().attr("href"))
        .and_then(|h| base.join(h).ok())
        .unwrap_or_else(|| base.clone());
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for a in doc.select(&sel) {
        let Some(href) = a.value().attr("href") else { continue };
        let Ok(mut u) = base.join(href.trim()) else { continue };
        if !matches!(u.scheme(), "http" | "https") {
            continue;
        }
        u.set_fragment(None);
        if seen.insert(u.to_string()) {
            out.push(u);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_readable_text() {
        let html = r#"<html><head><title>꽃게 &amp; 새우</title><style>.x{}</style>
            <script>var secret = 1;</script></head>
            <body><h1>제목</h1><p>첫 문단 <a href="https://example.com/x">링크</a>.</p>


            <p>둘째</p></body></html>"#;
        let page = html_to_text(html);
        assert_eq!(page.title.as_deref(), Some("꽃게 & 새우"));
        assert!(page.text.contains("첫 문단"));
        assert!(page.text.contains("https://example.com/x"), "{}", page.text);
        assert!(!page.text.contains("secret"));
        assert!(!page.text.contains("\n\n\n"));
    }

    #[test]
    fn page_window_paginates() {
        let text = "가".repeat(100);
        let first = page_window(&text, 0, 30);
        assert!(first.contains("offset=30"));
        let last = page_window(&text, 90, 30);
        assert!(last.contains("끝"));
        assert_eq!(page_window("짧음", 0, 30), "짧음");
    }

    #[test]
    fn links_are_absolute_and_deduplicated() {
        let base = Url::parse("https://docs.example.com/guide/intro.html").unwrap();
        let html = r##"<a href="setup.html">a</a><a href="/api/#x">b</a><a href="/api/">c</a>
            <a href="mailto:x@y">m</a><a href="https://other.org/p">o</a><a href="#top">t</a>"##;
        let links: Vec<String> = extract_links(html, &base).into_iter().map(|u| u.to_string()).collect();
        assert_eq!(
            links,
            vec![
                "https://docs.example.com/guide/setup.html",
                "https://docs.example.com/api/",
                "https://other.org/p",
                "https://docs.example.com/guide/intro.html",
            ]
        );
    }
}
