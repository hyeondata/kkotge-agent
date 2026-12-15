//! tantivy 색인.
//!
//! 필드:
//! - `url`, `source`: 정확히 일치 (필터·삭제용), 저장
//! - `title`, `body`: 기본 토크나이저(단어 단위, 소문자), BM25, 저장 (스니펫·오프라인 읽기)
//! - `cjk`: 한글·한자·가나 연속 구간만 2–3글자 n-gram 으로. "러스트는" 처럼 조사가 붙은 단어도
//!   "러스트" 로 찾을 수 있게 한다. 영어 문서는 이 필드가 거의 비어 색인이 커지지 않는다.

use std::path::Path;

use tantivy::collector::TopDocs;
use tantivy::directory::MmapDirectory;
use tantivy::query::{BooleanQuery, Occur, Query, QueryParser, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, STORED, STRING, Schema, TEXT, TextFieldIndexing, TextOptions, Value};
use tantivy::snippet::SnippetGenerator;
use tantivy::tokenizer::{LowerCaser, NgramTokenizer, TextAnalyzer, TokenStream};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term};

use crate::DocsError;

const CJK_TOKENIZER: &str = "kkotge_cjk_ngram";
const WRITER_HEAP: usize = 50_000_000;
/// 페이지 하나에서 저장할 최대 글자 수.
pub const MAX_PAGE_CHARS: usize = 200_000;

/// 색인할 페이지.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub text: String,
}

/// 검색 결과 하나.
#[derive(Clone, Debug, PartialEq)]
pub struct DocHit {
    pub score: f32,
    pub source: String,
    pub url: String,
    pub title: String,
    pub snippet: String,
}

#[derive(Clone, Copy)]
struct Fields {
    url: Field,
    source: Field,
    title: Field,
    body: Field,
    cjk: Field,
}

pub struct DocIndex {
    index: Index,
    reader: IndexReader,
    f: Fields,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let url = b.add_text_field("url", STRING | STORED);
    let source = b.add_text_field("source", STRING | STORED);
    let title = b.add_text_field("title", TEXT | STORED);
    let body = b.add_text_field("body", TEXT | STORED);
    let cjk_opts = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default().set_tokenizer(CJK_TOKENIZER).set_index_option(IndexRecordOption::WithFreqs),
    );
    let cjk = b.add_text_field("cjk", cjk_opts);
    (b.build(), Fields { url, source, title, body, cjk })
}

fn cjk_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(NgramTokenizer::new(2, 3, false).expect("valid ngram range")).filter(LowerCaser).build()
}

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{AC00}'..='\u{D7A3}' // 한글 음절
        | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' // 한글 자모
        | '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' // 한자
        | '\u{3040}'..='\u{30FF}' // 가나
    )
}

/// 한글·한자·가나가 이어진 구간들 (2글자 이상).
pub fn cjk_runs(text: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if is_cjk(c) {
            cur.push(c);
        } else if !cur.is_empty() {
            if cur.chars().count() >= 2 {
                runs.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 2 {
        runs.push(cur);
    }
    runs
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max).collect() }
}

impl DocIndex {
    /// 디렉터리의 색인을 열거나 새로 만든다.
    pub fn open(dir: &Path) -> Result<Self, DocsError> {
        std::fs::create_dir_all(dir)?;
        let (schema, f) = schema();
        let mmap = MmapDirectory::open(dir).map_err(|e| DocsError::Index(e.to_string()))?;
        let index = Index::open_or_create(mmap, schema).map_err(|e| {
            DocsError::Index(format!(
                "{e}. 색인 형식이 바뀌었을 수 있습니다: {} 를 지우고 `kkotge docs update` 로 다시 만드세요",
                dir.display()
            ))
        })?;
        index.tokenizers().register(CJK_TOKENIZER, cjk_analyzer());
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(|e: tantivy::TantivyError| DocsError::Index(e.to_string()))?;
        Ok(Self { index, reader, f })
    }

    fn writer(&self) -> Result<IndexWriter, DocsError> {
        self.index.writer(WRITER_HEAP).map_err(|e| match e {
            tantivy::TantivyError::LockFailure(..) => {
                DocsError::Busy("다른 작업이 문서 색인을 고치는 중입니다. 끝난 뒤 다시 시도하세요".into())
            }
            other => DocsError::Index(other.to_string()),
        })
    }

    /// 출처 하나의 문서를 통째로 바꾼다 (원자적: 커밋 전에는 이전 내용이 보인다).
    pub fn replace_source(&self, source: &str, pages: &[Page]) -> Result<usize, DocsError> {
        let mut w = self.writer()?;
        w.delete_term(Term::from_field_text(self.f.source, source));
        for p in pages {
            let mut doc = TantivyDocument::default();
            doc.add_text(self.f.url, &p.url);
            doc.add_text(self.f.source, source);
            doc.add_text(self.f.title, &p.title);
            let body = truncate(&p.text, MAX_PAGE_CHARS);
            for run in cjk_runs(&p.title).into_iter().chain(cjk_runs(&body)) {
                doc.add_text(self.f.cjk, &run);
            }
            doc.add_text(self.f.body, &body);
            w.add_document(doc).map_err(|e| DocsError::Index(e.to_string()))?;
        }
        w.commit().map_err(|e| DocsError::Index(e.to_string()))?;
        self.reader.reload().map_err(|e| DocsError::Index(e.to_string()))?;
        Ok(pages.len())
    }

    pub fn remove_source(&self, source: &str) -> Result<(), DocsError> {
        self.replace_source(source, &[]).map(|_| ())
    }

    /// 출처별 문서 수.
    pub fn count(&self, source: &str) -> usize {
        let searcher = self.reader.searcher();
        let q = TermQuery::new(Term::from_field_text(self.f.source, source), IndexRecordOption::Basic);
        searcher.search(&q, &tantivy::collector::Count).unwrap_or(0)
    }

    /// 검색. `source` 가 있으면 그 출처만.
    pub fn search(&self, query: &str, source: Option<&str>, limit: usize) -> Result<Vec<DocHit>, DocsError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let searcher = self.reader.searcher();

        // 단어 질의: 제목 가중 2배. 문법 오류는 너그럽게 무시.
        let mut parser = QueryParser::for_index(&self.index, vec![self.f.title, self.f.body]);
        parser.set_field_boost(self.f.title, 2.0);
        let (word_q, _errors) = parser.parse_query_lenient(query);

        // n-gram 질의: 검색어의 한글 구간을 같은 방식으로 쪼개 OR.
        let mut analyzer = cjk_analyzer();
        let mut grams: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for run in cjk_runs(query) {
            let mut ts = analyzer.token_stream(&run);
            while ts.advance() {
                let term = Term::from_field_text(self.f.cjk, &ts.token().text);
                grams.push((Occur::Should, Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))));
            }
        }

        let mut should: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Should, word_q.box_clone())];
        if !grams.is_empty() {
            should.push((Occur::Should, Box::new(BooleanQuery::new(grams))));
        }
        let text_q: Box<dyn Query> = Box::new(BooleanQuery::new(should));
        let final_q: Box<dyn Query> = match source {
            Some(s) => Box::new(BooleanQuery::new(vec![
                (Occur::Must, text_q),
                (
                    Occur::Must,
                    Box::new(TermQuery::new(Term::from_field_text(self.f.source, s), IndexRecordOption::Basic)),
                ),
            ])),
            None => text_q,
        };

        let top = searcher
            .search(&*final_q, &TopDocs::with_limit(limit.clamp(1, 50)).order_by_score())
            .map_err(|e| DocsError::Index(e.to_string()))?;
        let mut snippets = SnippetGenerator::create(&searcher, &*word_q, self.f.body).ok();
        if let Some(g) = snippets.as_mut() {
            g.set_max_num_chars(240);
        }

        let mut hits = Vec::new();
        for (score, addr) in top {
            let doc: TantivyDocument = searcher.doc(addr).map_err(|e| DocsError::Index(e.to_string()))?;
            let text = |f: Field| doc.get_first(f).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let body = text(self.f.body);
            let snippet = snippets
                .as_ref()
                .map(|g| g.snippet(&body).fragment().to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| fallback_snippet(&body, query, 240));
            hits.push(DocHit {
                score,
                source: text(self.f.source),
                url: text(self.f.url),
                title: text(self.f.title),
                snippet: snippet.split_whitespace().collect::<Vec<_>>().join(" "),
            });
        }
        Ok(hits)
    }

    /// 색인에 저장된 페이지 본문 (오프라인 읽기).
    pub fn page(&self, url: &str) -> Result<Option<Page>, DocsError> {
        let searcher = self.reader.searcher();
        let q = TermQuery::new(Term::from_field_text(self.f.url, url), IndexRecordOption::Basic);
        let top = searcher
            .search(&q, &TopDocs::with_limit(1).order_by_score())
            .map_err(|e| DocsError::Index(e.to_string()))?;
        let Some((_, addr)) = top.into_iter().next() else { return Ok(None) };
        let doc: TantivyDocument = searcher.doc(addr).map_err(|e| DocsError::Index(e.to_string()))?;
        let text = |f: Field| doc.get_first(f).and_then(|v| v.as_str()).unwrap_or("").to_string();
        Ok(Some(Page { url: text(self.f.url), title: text(self.f.title), text: text(self.f.body) }))
    }
}

/// 스니펫 생성기가 못 찾으면 (한글 부분 일치 등) 검색어가 처음 나오는 곳 주변을 보여 준다.
fn fallback_snippet(body: &str, query: &str, max: usize) -> String {
    let lower = body.to_lowercase();
    let pos = query.split_whitespace().filter_map(|w| lower.find(&w.to_lowercase())).min().unwrap_or(0);
    let start_char = lower[..pos].chars().count().saturating_sub(max / 3);
    body.chars().skip(start_char).take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str, title: &str, text: &str) -> Page {
        Page { url: url.into(), title: title.into(), text: text.into() }
    }

    #[test]
    fn cjk_runs_split_on_non_cjk() {
        // 한 글자 구간("가", "를")은 n-gram 을 만들 수 없어 버린다.
        assert_eq!(cjk_runs("Rust 러스트는 빠르다. 가 tokio를"), vec!["러스트는", "빠르다"]);
    }

    #[test]
    fn index_search_and_replace() {
        let dir = tempfile::tempdir().unwrap();
        let idx = DocIndex::open(dir.path()).unwrap();
        idx.replace_source(
            "tokio",
            &[
                page(
                    "https://tokio.rs/a",
                    "Spawning tasks",
                    "Use tokio::spawn to run a task concurrently on the runtime.",
                ),
                page("https://tokio.rs/b", "Channels", "mpsc channels send values between tasks."),
            ],
        )
        .unwrap();
        idx.replace_source(
            "ko",
            &[page("https://ko.example/x", "러스트 소개", "러스트는 메모리 안전성을 보장하는 언어입니다.")],
        )
        .unwrap();
        assert_eq!(idx.count("tokio"), 2);

        let hits = idx.search("spawn task", None, 5).unwrap();
        assert_eq!(hits[0].url, "https://tokio.rs/a");
        assert!(hits[0].snippet.contains("spawn"), "{}", hits[0].snippet);

        // 조사가 붙은 한국어도 n-gram 으로 찾는다.
        let hits = idx.search("메모리 안전", None, 5).unwrap();
        assert_eq!(hits[0].url, "https://ko.example/x");
        assert!(hits[0].snippet.contains("메모리"));

        // 출처 필터
        assert!(idx.search("channels", Some("ko"), 5).unwrap().is_empty());
        assert_eq!(idx.search("channels", Some("tokio"), 5).unwrap().len(), 1);

        // 교체: 이전 문서는 사라진다.
        idx.replace_source("tokio", &[page("https://tokio.rs/c", "Select", "tokio::select! waits on many futures.")])
            .unwrap();
        assert_eq!(idx.count("tokio"), 1);
        assert!(idx.search("channels", None, 5).unwrap().is_empty());
        assert_eq!(idx.page("https://tokio.rs/c").unwrap().unwrap().title, "Select");

        idx.remove_source("ko").unwrap();
        assert_eq!(idx.count("ko"), 0);

        // 다시 열어도 남아 있다.
        drop(idx);
        let idx = DocIndex::open(dir.path()).unwrap();
        assert_eq!(idx.count("tokio"), 1);
    }

    #[test]
    fn odd_queries_do_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let idx = DocIndex::open(dir.path()).unwrap();
        idx.replace_source("s", &[page("https://e.x/1", "T", "text body")]).unwrap();
        for q in ["", "   ", "\"unclosed", "a AND", "title:", "(((", "가"] {
            idx.search(q, None, 5).unwrap();
        }
    }
}
