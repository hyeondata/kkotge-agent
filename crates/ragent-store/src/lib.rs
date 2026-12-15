//! 세션 저장소.
//!
//! - 세션: 시스템 프롬프트 스냅샷, 프로바이더/모델, 작업 디렉터리, 누적 토큰
//! - 메시지: 세션별 순번(seq) 으로 추가만 한다. 압축 때만 통째로 교체한다.
//! - 검색: FTS5 (unicode61) 로 찾고, 결과가 없으면 부분 문자열 검색으로 한 번 더 찾는다
//!   (조사가 붙는 한국어처럼 공백 토큰이 잘 맞지 않는 경우 대비).
//!
//! `rusqlite::Connection` 은 동기 API 다. 비동기 코드에서는 `spawn_blocking` 으로 부른다.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::Utc;
use ragent_core::{Message, Usage};
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("SQLite 오류: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("저장된 메시지를 읽을 수 없습니다: {0}")]
    Corrupt(String),
    #[error("세션이 없습니다: {0}")]
    NotFound(String),
    #[error("세션 id `{0}` 가 여러 세션과 일치합니다. 더 길게 입력하세요")]
    Ambiguous(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id                 TEXT PRIMARY KEY,
    title              TEXT,
    provider           TEXT NOT NULL,
    model              TEXT NOT NULL,
    cwd                TEXT NOT NULL,
    system_prompt      TEXT NOT NULL,
    history_rewritten  INTEGER NOT NULL DEFAULT 0,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    input_tokens       INTEGER NOT NULL DEFAULT 0,
    output_tokens      INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS sessions_updated ON sessions(updated_at DESC);

CREATE TABLE IF NOT EXISTS messages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    role        TEXT NOT NULL,
    body        TEXT NOT NULL,
    text        TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    UNIQUE(session_id, seq)
);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    text, content='messages', content_rowid='id', tokenize='unicode61'
);
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    pub title: Option<String>,
    pub provider: String,
    pub model: String,
    pub cwd: String,
    pub history_rewritten: bool,
    pub created_at: String,
    pub updated_at: String,
    pub message_count: usize,
    pub usage: Usage,
}

#[derive(Clone, Debug)]
pub struct StoredSession {
    pub meta: SessionMeta,
    pub system_prompt: String,
    pub messages: Vec<Message>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub session_id: String,
    pub title: Option<String>,
    pub role: String,
    pub snippet: String,
    pub created_at: String,
}

pub struct NewSession<'a> {
    pub id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub cwd: &'a str,
    pub system_prompt: &'a str,
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // WAL 을 못 쓰는 파일시스템(일부 네트워크 드라이브)에서는 기본 저널로 계속한다.
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);")?;
        let version: Option<i64> =
            conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0)).optional()?;
        if version.is_none() {
            conn.execute("INSERT INTO schema_version(version) VALUES (?1)", [SCHEMA_VERSION])?;
        }
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // 잠금을 쥔 스레드가 패닉해도 SQLite 연결 자체는 일관성을 유지한다.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn create_session(&self, s: &NewSession<'_>) -> Result<()> {
        let ts = now();
        self.conn().execute(
            "INSERT INTO sessions(id, provider, model, cwd, system_prompt, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![s.id, s.provider, s.model, s.cwd, s.system_prompt, ts],
        )?;
        Ok(())
    }

    /// `start_seq` 부터 메시지를 추가한다. 이미 저장된 순번이면 오류.
    pub fn append_messages(&self, session_id: &str, start_seq: usize, messages: &[Message]) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        insert_messages(&tx, session_id, start_seq, messages)?;
        tx.execute("UPDATE sessions SET updated_at = ?2 WHERE id = ?1", params![session_id, now()])?;
        tx.commit()?;
        Ok(())
    }

    /// 압축 결과로 메시지 전체를 바꾼다.
    pub fn replace_messages(&self, session_id: &str, messages: &[Message]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE session_id = ?1", [session_id])?;
        insert_messages(&tx, session_id, 0, messages)?;
        tx.execute(
            "UPDATE sessions SET history_rewritten = 1, updated_at = ?2 WHERE id = ?1",
            params![session_id, now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.conn().execute("UPDATE sessions SET title = ?2 WHERE id = ?1", params![session_id, title])?;
        Ok(())
    }

    pub fn set_model(&self, session_id: &str, provider: &str, model: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET provider = ?2, model = ?3 WHERE id = ?1",
            params![session_id, provider, model],
        )?;
        Ok(())
    }

    pub fn add_usage(&self, session_id: &str, u: Usage) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET input_tokens = input_tokens + ?2, output_tokens = output_tokens + ?3,
                 cache_read_tokens = cache_read_tokens + ?4, cache_write_tokens = cache_write_tokens + ?5
             WHERE id = ?1",
            params![
                session_id,
                u.input_tokens as i64,
                u.output_tokens as i64,
                u.cache_read_tokens as i64,
                u.cache_write_tokens as i64
            ],
        )?;
        Ok(())
    }

    pub fn load(&self, session_id: &str) -> Result<StoredSession> {
        let conn = self.conn();
        let (meta, system_prompt) = conn
            .query_row(&format!("{META_SELECT} WHERE s.id = ?1"), [session_id], |r| {
                Ok((meta_from_row(r)?, r.get::<_, String>(13)?))
            })
            .optional()?
            .ok_or_else(|| StoreError::NotFound(session_id.into()))?;
        let mut stmt = conn.prepare("SELECT body FROM messages WHERE session_id = ?1 ORDER BY seq")?;
        let messages = stmt
            .query_map([session_id], |r| r.get::<_, String>(0))?
            .map(|row| {
                let body = row?;
                serde_json::from_str::<Message>(&body).map_err(|e| StoreError::Corrupt(e.to_string()))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(StoredSession { meta, system_prompt, messages })
    }

    pub fn list(&self, limit: usize) -> Result<Vec<SessionMeta>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("{META_SELECT} ORDER BY s.updated_at DESC LIMIT ?1"))?;
        let rows = stmt.query_map([limit as i64], meta_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// id 앞부분으로 세션을 찾는다. `last` 는 가장 최근 세션.
    pub fn resolve_id(&self, prefix: &str) -> Result<String> {
        let conn = self.conn();
        if prefix == "last" {
            return conn
                .query_row("SELECT id FROM sessions ORDER BY updated_at DESC LIMIT 1", [], |r| r.get(0))
                .optional()?
                .ok_or_else(|| StoreError::NotFound("저장된 세션이 없습니다".into()));
        }
        let pattern = format!("{}%", prefix.replace('%', "").replace('_', ""));
        let mut stmt = conn.prepare("SELECT id FROM sessions WHERE id LIKE ?1 LIMIT 2")?;
        let ids: Vec<String> = stmt.query_map([pattern], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        match ids.len() {
            0 => Err(StoreError::NotFound(prefix.into())),
            1 => Ok(ids.into_iter().next().expect("len 1")),
            _ => Err(StoreError::Ambiguous(prefix.into())),
        }
    }

    pub fn delete_session(&self, session_id: &str) -> Result<bool> {
        Ok(self.conn().execute("DELETE FROM sessions WHERE id = ?1", [session_id])? > 0)
    }

    /// 과거 대화 검색. `exclude` 세션(보통 현재 세션)은 뺀다.
    pub fn search(&self, query: &str, limit: usize, exclude: Option<&str>) -> Result<Vec<SearchHit>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let fts_query = query
            .split_whitespace()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" ");
        let exclude = exclude.unwrap_or("");
        let mut stmt = conn.prepare(
            "SELECT m.session_id, s.title, m.role,
                    snippet(messages_fts, 0, '[', ']', '…', 16), m.created_at
             FROM messages_fts
             JOIN messages m ON m.id = messages_fts.rowid
             JOIN sessions s ON s.id = m.session_id
             WHERE messages_fts MATCH ?1 AND m.session_id != ?2 AND m.role != 'tool'
             ORDER BY rank LIMIT ?3",
        )?;
        let hits: Vec<SearchHit> = stmt
            .query_map(params![fts_query, exclude, limit as i64], hit_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        if !hits.is_empty() {
            return Ok(hits);
        }
        let like = format!("%{}%", query.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let mut stmt = conn.prepare(
            "SELECT m.session_id, s.title, m.role, substr(m.text, max(1, instr(m.text, ?4) - 60), 200),
                    m.created_at
             FROM messages m JOIN sessions s ON s.id = m.session_id
             WHERE m.text LIKE ?1 ESCAPE '\\' AND m.session_id != ?2 AND m.role != 'tool'
             ORDER BY m.id DESC LIMIT ?3",
        )?;
        let hits = stmt
            .query_map(params![like, exclude, limit as i64, query], hit_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }
}

const META_SELECT: &str = "SELECT s.id, s.title, s.provider, s.model, s.cwd, s.history_rewritten,
        s.created_at, s.updated_at,
        (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
        s.input_tokens, s.output_tokens, s.cache_read_tokens, s.cache_write_tokens, s.system_prompt
    FROM sessions s";

fn meta_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionMeta> {
    let n = |i: usize| -> rusqlite::Result<u64> { Ok(r.get::<_, i64>(i)?.max(0) as u64) };
    Ok(SessionMeta {
        id: r.get(0)?,
        title: r.get(1)?,
        provider: r.get(2)?,
        model: r.get(3)?,
        cwd: r.get(4)?,
        history_rewritten: r.get::<_, i64>(5)? != 0,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        message_count: n(8)? as usize,
        usage: Usage {
            input_tokens: n(9)?,
            output_tokens: n(10)?,
            cache_read_tokens: n(11)?,
            cache_write_tokens: n(12)?,
        },
    })
}

fn hit_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SearchHit> {
    Ok(SearchHit {
        session_id: r.get(0)?,
        title: r.get(1)?,
        role: r.get(2)?,
        snippet: r.get::<_, String>(3)?.replace('\n', " "),
        created_at: r.get(4)?,
    })
}

fn insert_messages(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    start_seq: usize,
    messages: &[Message],
) -> Result<()> {
    let ts = now();
    let mut stmt = tx.prepare(
        "INSERT INTO messages(session_id, seq, role, body, text, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for (i, m) in messages.iter().enumerate() {
        let body = serde_json::to_string(m).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        stmt.execute(params![session_id, (start_seq + i) as i64, m.role().as_str(), body, m.text(), ts])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ragent_core::ToolCall;

    fn new_session(store: &Store, id: &str) {
        store
            .create_session(&NewSession { id, provider: "p", model: "m", cwd: "/tmp", system_prompt: "sys" })
            .unwrap();
    }

    #[test]
    fn roundtrip_append_load_and_usage() {
        let store = Store::open_in_memory().unwrap();
        new_session(&store, "abc123");
        let call = ToolCall { id: "c".into(), name: "read_file".into(), arguments: "{}".into() };
        let msgs = vec![
            Message::user("hello"),
            Message::Assistant { content: None, tool_calls: vec![call.clone()], reasoning: None, provider_raw: None },
            Message::tool_result(&call, "file body", false),
        ];
        store.append_messages("abc123", 0, &msgs[..1]).unwrap();
        store.append_messages("abc123", 1, &msgs[1..]).unwrap();
        assert!(store.append_messages("abc123", 1, &msgs[1..2]).is_err(), "같은 seq 재사용 금지");
        store.add_usage("abc123", Usage { input_tokens: 5, output_tokens: 2, ..Default::default() }).unwrap();
        let s = store.load("abc123").unwrap();
        assert_eq!(s.messages, msgs);
        assert_eq!(s.system_prompt, "sys");
        assert_eq!(s.meta.message_count, 3);
        assert_eq!(s.meta.usage.input_tokens, 5);
        assert_eq!(store.resolve_id("abc").unwrap(), "abc123");
        assert_eq!(store.resolve_id("last").unwrap(), "abc123");
    }

    #[test]
    fn replace_marks_rewritten_and_reindexes() {
        let store = Store::open_in_memory().unwrap();
        new_session(&store, "s1");
        new_session(&store, "s2");
        store.append_messages("s1", 0, &[Message::user("zebra crossing")]).unwrap();
        assert_eq!(store.search("zebra", 10, Some("s2")).unwrap().len(), 1);
        store.replace_messages("s1", &[Message::user("summary only")]).unwrap();
        assert!(store.search("zebra", 10, Some("s2")).unwrap().is_empty());
        assert!(store.load("s1").unwrap().meta.history_rewritten);
    }

    #[test]
    fn search_excludes_current_and_falls_back_to_substring() {
        let store = Store::open_in_memory().unwrap();
        new_session(&store, "old");
        new_session(&store, "cur");
        store.append_messages("old", 0, &[Message::user("러스트로 에이전트를 만들었다")]).unwrap();
        store.append_messages("cur", 0, &[Message::user("에이전트")]).unwrap();
        let hits = store.search("에이전트", 5, Some("cur")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "old");
        assert!(store.search("\"; DROP TABLE x", 5, None).unwrap().is_empty());
    }

    #[test]
    fn ambiguous_prefix_is_an_error() {
        let store = Store::open_in_memory().unwrap();
        new_session(&store, "aa1");
        new_session(&store, "aa2");
        assert!(matches!(store.resolve_id("aa"), Err(StoreError::Ambiguous(_))));
        assert!(matches!(store.resolve_id("zz"), Err(StoreError::NotFound(_))));
    }
}
