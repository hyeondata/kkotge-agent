//! 범위를 정한 너비 우선 크롤러.
//!
//! - 시작 URL 과 같은 출처(스킴·호스트·포트)이고 경로가 `prefix` 로 시작하는 페이지만 따라간다.
//! - robots.txt 를 지키고, `Crawl-delay` 가 있으면 따른다 (최대 10초).
//! - 가져오기는 [`kkotge_web::fetch`] 를 쓰므로 SSRF 검사·크기 제한이 그대로 적용된다.
//! - 페이지 사이에 `delay` 만큼 쉰다 (기본 200ms). 한 번에 하나씩만 요청한다.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use kkotge_web::WebEnv;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::Source;
use crate::index::Page;
use crate::robots::Robots;

/// 따라가지 않을 확장자 (텍스트가 아닌 파일).
const SKIP_EXT: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".pdf", ".zip", ".gz", ".tgz", ".tar", ".whl", ".exe",
    ".dmg", ".mp4", ".mp3", ".woff", ".woff2", ".ttf", ".css", ".js", ".map", ".wasm",
];
/// 이보다 짧은 본문은 색인하지 않는다 (리다이렉트 안내, 빈 목차 등).
const MIN_TEXT_CHARS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Fetched { url: String, done: usize, queued: usize },
    Failed { url: String, error: String },
}

#[derive(Debug, Default)]
pub struct CrawlReport {
    pub pages: Vec<Page>,
    pub failed: usize,
    pub skipped_by_robots: usize,
    /// 취소되어 중간에 멈췄는지.
    pub cancelled: bool,
}

/// `source.url` 의 디렉터리를 기본 범위로 쓴다: `/docs/stable/index.html` → `/docs/stable/`.
pub fn default_prefix(url: &Url) -> String {
    let path = url.path();
    match path.rfind('/') {
        Some(i) => path[..=i].to_string(),
        None => "/".into(),
    }
}

fn in_scope(url: &Url, start: &Url, prefix: &str) -> bool {
    url.origin() == start.origin() && url.path().starts_with(prefix) && {
        let p = url.path().to_ascii_lowercase();
        !SKIP_EXT.iter().any(|e| p.ends_with(e))
    }
}

/// 같은 페이지를 두 번 가져오지 않도록: 프래그먼트 제거, `index.html` 과 디렉터리 동일 취급.
fn canonical(url: &Url) -> String {
    let mut u = url.clone();
    u.set_fragment(None);
    let s = u.to_string();
    s.strip_suffix("index.html").map(str::to_string).unwrap_or(s)
}

fn path_and_query(url: &Url) -> String {
    match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    }
}

async fn load_robots(env: &WebEnv, start: &Url, cancel: &CancellationToken) -> Robots {
    let Ok(robots_url) = start.join("/robots.txt") else { return Robots::default() };
    match kkotge_web::fetch(env, robots_url.as_str(), cancel).await {
        Ok(f) if f.ok() => Robots::parse(&f.page.text),
        _ => Robots::default(),
    }
}

pub async fn crawl(
    env: &WebEnv,
    source: &Source,
    cancel: &CancellationToken,
    delay: Duration,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<CrawlReport, String> {
    let start = Url::parse(&source.url).map_err(|e| format!("시작 URL 이 올바르지 않습니다: {e}"))?;
    let prefix = source.prefix.clone().unwrap_or_else(|| default_prefix(&start));
    let robots = load_robots(env, &start, cancel).await;
    let delay = match robots.crawl_delay_secs {
        Some(s) if s > 0.0 => delay.max(Duration::from_secs_f64(s.min(10.0))),
        _ => delay,
    };

    let mut report = CrawlReport::default();
    let mut queue: VecDeque<(Url, usize)> = VecDeque::from([(start.clone(), 0)]);
    let mut seen: HashSet<String> = HashSet::from([canonical(&start)]);

    while let Some((url, depth)) = queue.pop_front() {
        if report.pages.len() >= source.max_pages {
            break;
        }
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        if !robots.allowed(&path_and_query(&url)) {
            report.skipped_by_robots += 1;
            continue;
        }
        if !report.pages.is_empty() || report.failed > 0 {
            tokio::select! {
                _ = cancel.cancelled() => { report.cancelled = true; break; }
                _ = tokio::time::sleep(delay) => {}
            }
        }
        let fetched = match kkotge_web::fetch(env, url.as_str(), cancel).await {
            Ok(f) if f.ok() => f,
            Ok(f) => {
                report.failed += 1;
                progress(Progress::Failed { url: url.to_string(), error: format!("HTTP {}", f.status) });
                continue;
            }
            Err(e) if cancel.is_cancelled() => {
                let _ = e;
                report.cancelled = true;
                break;
            }
            Err(e) => {
                report.failed += 1;
                progress(Progress::Failed { url: url.to_string(), error: e });
                continue;
            }
        };
        // 리다이렉트로 범위 밖에 나갔으면 버린다.
        if !in_scope(&fetched.final_url, &start, &prefix) {
            continue;
        }
        seen.insert(canonical(&fetched.final_url));
        if depth < source.max_depth {
            for link in &fetched.links {
                if in_scope(link, &start, &prefix) && seen.insert(canonical(link)) {
                    queue.push_back((link.clone(), depth + 1));
                }
            }
        }
        let text = fetched.page.text;
        if text.chars().count() >= MIN_TEXT_CHARS {
            let title = fetched.page.title.unwrap_or_else(|| fetched.final_url.path().to_string());
            report.pages.push(Page { url: fetched.final_url.to_string(), title, text });
            progress(Progress::Fetched {
                url: fetched.final_url.to_string(),
                done: report.pages.len(),
                queued: queue.len(),
            });
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_and_scope() {
        let start = Url::parse("https://pytorch.org/docs/stable/index.html").unwrap();
        let prefix = default_prefix(&start);
        assert_eq!(prefix, "/docs/stable/");
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(in_scope(&u("https://pytorch.org/docs/stable/nn.html"), &start, &prefix));
        assert!(!in_scope(&u("https://pytorch.org/docs/2.0/nn.html"), &start, &prefix));
        assert!(!in_scope(&u("https://other.org/docs/stable/x"), &start, &prefix));
        assert!(!in_scope(&u("http://pytorch.org/docs/stable/x"), &start, &prefix));
        assert!(!in_scope(&u("https://pytorch.org/docs/stable/_images/a.png"), &start, &prefix));
        assert_eq!(canonical(&u("https://a.b/docs/index.html#x")), "https://a.b/docs/");
    }
}
