//! 문서 크롤 검색: 지정한 문서 사이트를 크롤링해 로컬 tantivy 색인으로 검색한다.
//!
//! ```text
//! ~/.kkotge/docs/
//! ├── sources.json   등록한 출처 목록
//! └── index/         tantivy 색인 (제목·본문 BM25 + 한글 n-gram)
//! ```
//!
//! 외부 검색 API 없이 오프라인으로 동작하며, 사내 문서·특정 라이브러리 문서처럼 범위가 정해진 검색에 맞다.

pub mod crawl;
pub mod index;
pub mod robots;

use std::path::{Path, PathBuf};
use std::time::Duration;

use kkotge_web::WebEnv;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub use crawl::{CrawlReport, Progress};
pub use index::{DocHit, DocIndex, Page};

#[derive(Debug, thiserror::Error)]
pub enum DocsError {
    #[error("문서 색인 오류: {0}")]
    Index(String),
    #[error("{0}")]
    Busy(String),
    #[error("파일 오류: {0}")]
    Io(#[from] std::io::Error),
    #[error("sources.json 오류: {0}")]
    Json(#[from] serde_json::Error),
    #[error("등록된 문서 출처 `{0}` 가 없습니다")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("크롤링 실패: {0}")]
    Crawl(String),
}

/// 등록한 문서 출처.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// 짧은 이름 (영문·숫자·`-`·`_`). 검색 필터와 갱신에 쓴다.
    pub name: String,
    /// 크롤링 시작 URL.
    pub url: String,
    /// 따라갈 경로 접두어. 없으면 시작 URL 의 디렉터리.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default = "default_max_pages")]
    pub max_pages: usize,
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    #[serde(default)]
    pub pages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_crawled: Option<String>,
}

fn default_max_pages() -> usize {
    300
}

fn default_max_depth() -> usize {
    6
}

impl Source {
    pub fn new(name: &str, url: &str) -> Result<Self, DocsError> {
        validate_name(name)?;
        let parsed = url::Url::parse(url).map_err(|e| DocsError::Invalid(format!("URL 이 올바르지 않습니다: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(DocsError::Invalid("http/https URL 만 등록할 수 있습니다".into()));
        }
        Ok(Self {
            name: name.to_string(),
            url: parsed.to_string(),
            prefix: None,
            max_pages: default_max_pages(),
            max_depth: default_max_depth(),
            pages: 0,
            last_crawled: None,
        })
    }
}

fn validate_name(name: &str) -> Result<(), DocsError> {
    let ok =
        !name.is_empty() && name.len() <= 40 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(DocsError::Invalid(format!("이름 `{name}` 은 영문·숫자·-·_ 로 40자 이하여야 합니다")))
    }
}

/// 문서 라이브러리: 출처 목록 + 색인.
pub struct Library {
    dir: PathBuf,
}

impl Library {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn sources_path(&self) -> PathBuf {
        self.dir.join("sources.json")
    }

    pub fn sources(&self) -> Result<Vec<Source>, DocsError> {
        match std::fs::read_to_string(self.sources_path()) {
            Ok(s) => Ok(serde_json::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn save_sources(&self, sources: &[Source]) -> Result<(), DocsError> {
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join("sources.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(sources)?)?;
        std::fs::rename(tmp, self.sources_path())?;
        Ok(())
    }

    pub fn source(&self, name: &str) -> Result<Source, DocsError> {
        self.sources()?.into_iter().find(|s| s.name == name).ok_or_else(|| DocsError::NotFound(name.into()))
    }

    /// 출처를 추가하거나 같은 이름이면 바꾼다.
    pub fn upsert(&self, source: Source) -> Result<(), DocsError> {
        let mut all = self.sources()?;
        match all.iter_mut().find(|s| s.name == source.name) {
            Some(s) => *s = source,
            None => all.push(source),
        }
        self.save_sources(&all)
    }

    pub fn index(&self) -> Result<DocIndex, DocsError> {
        DocIndex::open(&self.dir.join("index"))
    }

    /// 출처와 그 문서를 지운다.
    pub fn remove(&self, name: &str) -> Result<(), DocsError> {
        let mut all = self.sources()?;
        let before = all.len();
        all.retain(|s| s.name != name);
        if all.len() == before {
            return Err(DocsError::NotFound(name.into()));
        }
        self.index()?.remove_source(name)?;
        self.save_sources(&all)
    }

    /// 출처 하나를 크롤링해 색인을 통째로 바꾼다. 아무 페이지도 못 얻으면 기존 색인을 지키고 오류.
    pub async fn update(
        &self,
        env: &WebEnv,
        name: &str,
        cancel: &CancellationToken,
        delay: Duration,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<CrawlReport, DocsError> {
        let mut source = self.source(name)?;
        let report = crawl::crawl(env, &source, cancel, delay, progress).await.map_err(DocsError::Crawl)?;
        if report.pages.is_empty() {
            let why = if report.cancelled { "중단됨" } else { "가져온 페이지가 없음" };
            return Err(DocsError::Crawl(format!("{name}: {why}. 기존 색인은 그대로 둡니다")));
        }
        let index = self.index()?;
        let pages = report.pages.clone();
        let source_name = source.name.clone();
        tokio::task::spawn_blocking(move || index.replace_source(&source_name, &pages))
            .await
            .map_err(|e| DocsError::Index(e.to_string()))??;
        source.pages = report.pages.len();
        source.last_crawled = Some(now_rfc3339());
        self.upsert(source)?;
        Ok(report)
    }
}

fn now_rfc3339() -> String {
    // chrono 없이 UTC 초 단위로.
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // 1970-01-01 부터의 날짜 계산 (그레고리력).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kkotge_config::WebConfig;

    #[test]
    fn names_are_validated() {
        assert!(Source::new("tokio-docs_1", "https://tokio.rs/").is_ok());
        assert!(Source::new("../x", "https://tokio.rs/").is_err());
        assert!(Source::new("한글", "https://tokio.rs/").is_err());
        assert!(Source::new("ok", "file:///etc").is_err());
    }

    #[test]
    fn timestamp_format() {
        let t = now_rfc3339();
        assert_eq!(t.len(), 20);
        assert!(t.starts_with("20") && t.ends_with('Z'));
    }

    async fn serve_site() -> String {
        use axum::{Router, http::header, routing::get};
        fn html(title: &str, body: &str) -> ([(header::HeaderName, &'static str); 1], String) {
            (
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                format!("<html><head><title>{title}</title></head><body>{body}</body></html>"),
            )
        }
        let app = Router::new()
            .route("/robots.txt", get(|| async { "User-agent: *\nDisallow: /docs/secret\n" }))
            .route("/docs/", get(|| async {
                html("시작", "<p>문서 시작 페이지입니다. 아래 링크를 따라가세요. 충분히 긴 본문이 필요합니다.</p>\
                    <a href='guide.html'>가이드</a> <a href='/docs/secret.html'>비밀</a> <a href='/other/'>범위 밖</a> <a href='logo.png'>그림</a>")
            }))
            .route("/docs/guide.html", get(|| async {
                html("설치 가이드", "<p>kkotge 를 설치하려면 cargo install 을 실행합니다. 데이터 파이프라인 예제도 있습니다.</p><a href='./'>처음</a>")
            }))
            .route("/docs/secret.html", get(|| async { html("비밀", "<p>robots.txt 가 막은 페이지라 색인되면 안 됩니다. 충분히 긴 본문입니다.</p>") }))
            .route("/other/", get(|| async { html("밖", "<p>범위 밖 페이지라 크롤링하면 안 됩니다. 충분히 긴 본문입니다.</p>") }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn crawl_index_and_search_end_to_end() {
        let base = serve_site().await;
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::new(dir.path());
        lib.upsert(Source::new("local", &format!("{base}/docs/")).unwrap()).unwrap();
        let env = WebEnv::new(WebConfig { allow_private_hosts: true, ..Default::default() }, Default::default());
        let seen = std::sync::Mutex::new(Vec::new());
        let report = lib
            .update(&env, "local", &CancellationToken::new(), Duration::from_millis(1), &|p| {
                seen.lock().unwrap().push(p)
            })
            .await
            .unwrap();
        let urls: Vec<String> = report.pages.iter().map(|p| p.url.clone()).collect();
        assert_eq!(urls, vec![format!("{base}/docs/"), format!("{base}/docs/guide.html")]);
        assert_eq!(report.skipped_by_robots, 1);
        assert_eq!(lib.source("local").unwrap().pages, 2);
        assert!(lib.source("local").unwrap().last_crawled.is_some());

        let hits = lib.index().unwrap().search("설치", None, 5).unwrap();
        assert_eq!(hits[0].title, "설치 가이드");
        assert!(hits[0].snippet.contains("설치"));
        let hits = lib.index().unwrap().search("파이프라인", Some("local"), 5).unwrap();
        assert_eq!(hits.len(), 1);

        lib.remove("local").unwrap();
        assert!(lib.sources().unwrap().is_empty());
        assert!(lib.index().unwrap().search("설치", None, 5).unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_crawl_keeps_previous_index() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::new(dir.path());
        lib.index()
            .unwrap()
            .replace_source("x", &[Page { url: "u".into(), title: "old".into(), text: "old text".into() }])
            .unwrap();
        // 내부망 차단 상태에서 localhost 는 가져올 수 없다 → 페이지 0개 → 오류, 기존 색인 유지.
        lib.upsert(Source::new("x", "http://127.0.0.1:9/docs/").unwrap()).unwrap();
        let env = WebEnv::new(WebConfig::default(), Default::default());
        let err = lib.update(&env, "x", &CancellationToken::new(), Duration::ZERO, &|_| {}).await.unwrap_err();
        assert!(err.to_string().contains("기존 색인"));
        assert_eq!(lib.index().unwrap().count("x"), 1);
    }
}
