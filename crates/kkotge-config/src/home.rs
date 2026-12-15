use std::io;
use std::path::{Path, PathBuf};

/// 상태 디렉터리. 모든 경로는 여기서만 만든다.
///
/// ```text
/// $KKOTGE_HOME (기본 ~/.kkotge)
/// ├── config.toml
/// ├── skills/         사용자 스킬 (<이름>/SKILL.md)
/// ├── .env              비밀값 (API 키)
/// ├── SOUL.md           에이전트 정체성 (선택)
/// ├── memories/         MEMORY.md, USER.md
/// ├── state.db          세션 저장소 (SQLite)
/// ├── spillover/        잘린 도구 결과 원문
/// └── history           REPL 입력 기록
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 명시 경로 → `$KKOTGE_HOME` → `~/.kkotge`.
    pub fn resolve(explicit: Option<PathBuf>) -> io::Result<Self> {
        if let Some(p) = explicit {
            return Ok(Self::new(p));
        }
        if let Some(p) = std::env::var_os("KKOTGE_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self::new(PathBuf::from(p)));
        }
        let home = dirs::home_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "홈 디렉터리를 찾을 수 없습니다"))?;
        Ok(Self::new(home.join(".kkotge")))
    }

    pub fn ensure(&self) -> io::Result<()> {
        std::fs::create_dir_all(self.memories_dir())?;
        std::fs::create_dir_all(self.spillover_dir())?;
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    pub fn env_path(&self) -> PathBuf {
        self.root.join(".env")
    }
    pub fn soul_path(&self) -> PathBuf {
        self.root.join("SOUL.md")
    }
    pub fn memories_dir(&self) -> PathBuf {
        self.root.join("memories")
    }
    pub fn state_db(&self) -> PathBuf {
        self.root.join("state.db")
    }
    pub fn spillover_dir(&self) -> PathBuf {
        self.root.join("spillover")
    }
    /// MCP 서버 stderr 등 로그.
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    /// 구독 로그인 토큰 (`codex.json` 등, 권한 0600).
    pub fn auth_dir(&self) -> PathBuf {
        self.root.join("auth")
    }
    pub fn codex_auth_path(&self) -> PathBuf {
        self.auth_dir().join("codex.json")
    }
    /// 문서 크롤 검색: sources.json 과 tantivy 색인.
    pub fn docs_dir(&self) -> PathBuf {
        self.root.join("docs")
    }
    /// 게이트웨이 상태 (채팅 → 세션 매핑).
    pub fn gateway_dir(&self) -> PathBuf {
        self.root.join("gateway")
    }
    /// 사용자 스킬: `skills/<이름>/SKILL.md`.
    pub fn skills_dir(&self) -> PathBuf {
        self.root.join("skills")
    }
    pub fn history_path(&self) -> PathBuf {
        self.root.join("history")
    }
}
