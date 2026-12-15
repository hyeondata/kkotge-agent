//! 웹 접근 공용 크레이트 (순수 Rust).
//!
//! - [`safety`]: SSRF 방지 주소 검사와 필터링 DNS 리졸버
//! - [`html`]: HTML → 텍스트, 링크 추출
//! - [`fetch`]: 안전한 URL 가져오기 (도구와 문서 크롤러가 같이 쓴다)
//! - [`search`]: 검색 API (Tavily, Brave, SearXNG) 와 키 없는 내장 메타검색
//! - [`engines`]: 내장 메타검색이 묻는 검색 엔진들 (DuckDuckGo, Bing, Wikipedia)

pub mod engines;
pub mod fetch;
pub mod html;
pub mod safety;
pub mod search;

use std::sync::OnceLock;
use std::time::Duration;

use kkotge_config::{Secrets, WebConfig};

pub use fetch::{Fetched, fetch};
pub use html::{PageText, html_to_text, page_window, strip_tags};
pub use search::{SearchOutcome, SearchResult, search};

/// 자기 자신을 밝히는 User-Agent (페이지 가져오기, API, Wikipedia).
pub const USER_AGENT: &str =
    concat!("kkotge-agent/", env!("CARGO_PKG_VERSION"), " (+https://github.com/hyeondata/kkotge-agent)");
/// 검색 결과 페이지를 읽을 때 쓰는 브라우저 User-Agent. 일부 엔진은 봇 UA 에 결과를 주지 않는다.
pub const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";
const MAX_REDIRECTS: usize = 5;

/// 웹 설정, 비밀값, HTTP 클라이언트 (처음 쓸 때 만든다).
#[derive(Default)]
pub struct WebEnv {
    pub cfg: WebConfig,
    pub secrets: Secrets,
    fetch_client: OnceLock<Result<reqwest::Client, String>>,
    api_client: OnceLock<Result<reqwest::Client, String>>,
    engine_client: OnceLock<Result<reqwest::Client, String>>,
}

impl WebEnv {
    pub fn new(cfg: WebConfig, secrets: Secrets) -> Self {
        Self { cfg, secrets, ..Default::default() }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.fetch_timeout_secs.max(1))
    }

    /// 임의 URL 을 가져오는 클라이언트: 필터링 리졸버 + 리다이렉트 단계별 검사.
    pub fn fetch_client(&self) -> Result<&reqwest::Client, String> {
        let allow_private = self.cfg.allow_private_hosts;
        let timeout = self.timeout();
        self.fetch_client
            .get_or_init(|| {
                let redirect = reqwest::redirect::Policy::custom(move |attempt| {
                    if attempt.previous().len() >= MAX_REDIRECTS {
                        attempt.error(format!("리다이렉트가 {MAX_REDIRECTS}번을 넘었습니다"))
                    } else if let Err(e) = safety::check_url(attempt.url(), allow_private) {
                        attempt.error(e)
                    } else {
                        attempt.follow()
                    }
                });
                reqwest::Client::builder()
                    .user_agent(USER_AGENT)
                    .timeout(timeout)
                    .connect_timeout(Duration::from_secs(10))
                    .redirect(redirect)
                    // allow_private 여도 메타데이터는 걸러야 하므로 리졸버는 항상 쓴다.
                    .dns_resolver(safety::FilteringResolver { allow_private })
                    .build()
                    .map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(|e| format!("HTTP 클라이언트를 만들 수 없습니다: {e}"))
    }

    /// 검색 API 클라이언트. 자체 호스팅 SearXNG 가 localhost 일 수 있어 주소 검사를 하지 않는다.
    pub fn api_client(&self) -> Result<&reqwest::Client, String> {
        let timeout = self.timeout();
        self.api_client
            .get_or_init(|| {
                reqwest::Client::builder().user_agent(USER_AGENT).timeout(timeout).build().map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(|e| format!("HTTP 클라이언트를 만들 수 없습니다: {e}"))
    }

    /// 내장 메타검색 엔진용 클라이언트 (고정된 검색 엔진 주소에만 쓴다).
    pub fn engine_client(&self) -> Result<&reqwest::Client, String> {
        self.engine_client
            .get_or_init(|| {
                reqwest::Client::builder()
                    .user_agent(BROWSER_USER_AGENT)
                    .timeout(Duration::from_secs(self.cfg.builtin_engine_timeout_secs.max(1)))
                    .build()
                    .map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(|e| format!("HTTP 클라이언트를 만들 수 없습니다: {e}"))
    }
}

/// reqwest 오류는 원인이 source 사슬 깊숙이 있다 (예: 차단한 리졸버 메시지).
pub fn error_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        let m = s.to_string();
        if !msg.contains(&m) {
            msg.push_str(": ");
            msg.push_str(&m);
        }
        src = s.source();
    }
    msg
}

/// 한글이 들어 있는지 (검색 언어 고르기).
pub(crate) fn has_hangul(s: &str) -> bool {
    s.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c) || ('\u{3131}'..='\u{318E}').contains(&c))
}
