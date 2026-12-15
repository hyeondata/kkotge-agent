//! `kkotge`: 터미널 AI 에이전트.

mod approver;
mod commands;
mod render;
mod repl;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kkotge_agent::Runtime;
use kkotge_config::{ApprovalMode, Config, Home, Secrets};
use kkotge_store::Store;

#[derive(Parser)]
#[command(name = "kkotge", version, about = "Rust 로 만든 터미널 AI 에이전트")]
struct Cli {
    /// 질문 하나를 실행하고 끝낸다 (대화형 REPL 없이).
    #[arg(short, long, value_name = "TEXT")]
    query: Option<String>,
    /// 저장된 세션 이어가기 (ID 접두어 또는 `last`).
    #[arg(short, long, value_name = "ID")]
    resume: Option<String>,
    /// 모델 이름 (설정 파일의 model.name 대신).
    #[arg(short, long)]
    model: Option<String>,
    /// 프로바이더 이름 (anthropic, openai, openrouter, ollama 또는 설정의 사용자 정의).
    #[arg(short, long)]
    provider: Option<String>,
    /// 위험한 명령도 묻지 않고 실행한다 (차단 규칙은 그대로 적용).
    #[arg(long)]
    yolo: bool,
    /// 추론 요약을 화면에 보여 준다.
    #[arg(long)]
    show_reasoning: bool,
    /// 데이터 디렉터리 (기본: $KKOTGE_HOME 또는 ~/.kkotge).
    #[arg(long, value_name = "DIR", global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// 저장된 세션 관리.
    Sessions {
        #[command(subcommand)]
        action: SessionsCmd,
    },
    /// 설정 파일.
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// 설치와 인증 상태를 점검한다.
    Doctor,
    /// 구독 계정으로 로그인한다 (현재 `codex`: ChatGPT 계정).
    Login {
        /// 로그인할 서비스.
        service: LoginService,
        /// 경고 확인을 건너뛴다 (비대화형 실행용).
        #[arg(long)]
        yes: bool,
    },
    /// 저장된 구독 로그인 토큰을 지운다.
    Logout { service: LoginService },
    /// MCP 서버 연결 확인.
    Mcp {
        #[command(subcommand)]
        action: McpCmd,
    },
    /// 웹 UI 서버를 연다 (브라우저에서 대화). 기본 127.0.0.1:8787.
    Serve {
        /// 포트 (0 이면 빈 포트).
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// 주소. 루프백이 아닌 주소로 열면 같은 네트워크의 누구나 토큰만 있으면 접속할 수 있습니다.
        #[arg(long, default_value = "127.0.0.1")]
        host: std::net::IpAddr,
        /// 승인 요청을 기다리는 시간(초). 지나면 거부합니다.
        #[arg(long, default_value_t = 600)]
        approval_timeout: u64,
    },
    /// 메시징 게이트웨이: 텔레그램·슬랙에서 에이전트와 대화. 설정은 config.toml 의 [gateway].
    Gateway,
    /// 스킬 목록과 내용 보기.
    Skills {
        #[command(subcommand)]
        action: SkillsCmd,
    },
    /// 문서 크롤 검색: 문서 사이트를 크롤링해 로컬 색인으로 검색한다.
    Docs {
        #[command(subcommand)]
        action: DocsCmd,
    },
}

#[derive(Subcommand)]
pub enum McpCmd {
    /// 설정한 서버에 연결해 상태와 도구 목록을 보여 준다.
    List,
}

#[derive(Subcommand)]
pub enum SkillsCmd {
    /// 찾은 스킬 목록 (프로젝트 → 사용자 → 추가 디렉터리 순으로 우선).
    List,
    /// 스킬의 SKILL.md 와 파일 목록.
    Show { name: String },
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum LoginService {
    /// ChatGPT 계정 (Plus/Pro 등). Codex 백엔드를 쓴다.
    Codex,
}

#[derive(Subcommand)]
pub enum DocsCmd {
    /// 문서 사이트를 등록하고 크롤링한다.
    Add {
        /// 출처 이름 (영문·숫자·-·_).
        name: String,
        /// 크롤링 시작 URL.
        url: String,
        /// 따라갈 경로 접두어 (기본: URL 의 디렉터리).
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, default_value_t = 300)]
        max_pages: usize,
        #[arg(long, default_value_t = 6)]
        max_depth: usize,
        /// 등록만 하고 크롤링은 나중에.
        #[arg(long)]
        no_crawl: bool,
    },
    /// 등록된 출처 목록.
    List,
    /// 다시 크롤링 (이름을 생략하면 전부).
    Update { name: Option<String> },
    /// 출처와 색인을 지운다.
    Remove { name: String },
    /// 색인 검색.
    Search {
        query: String,
        #[arg(short, long)]
        source: Option<String>,
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
    },
}

#[derive(Subcommand)]
pub enum SessionsCmd {
    /// 최근 세션 목록.
    List {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// 세션 대화 내용 보기.
    Show { id: String },
    /// 모든 세션에서 전문 검색.
    Search {
        query: String,
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
    },
    /// 세션 삭제.
    Delete { id: String },
}

#[derive(Subcommand)]
pub enum ConfigCmd {
    /// 설정 파일 경로.
    Path,
    /// 실제로 적용되는 설정 (기본값 포함).
    Show,
    /// 주석이 달린 기본 설정 파일을 만든다.
    Init {
        #[arg(long)]
        force: bool,
    },
}

pub struct Options {
    pub provider: String,
    pub model: String,
    pub show_reasoning: bool,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("KKOTGE_LOG").unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .init();
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("오류: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<std::process::ExitCode> {
    let home = Home::resolve(cli.home.clone()).context("데이터 디렉터리를 찾을 수 없습니다")?;
    match cli.command {
        Some(Command::Config { action }) => return commands::config(&home, action).map(|_| Default::default()),
        Some(Command::Doctor) => return commands::doctor(&home).await,
        Some(Command::Login { service: LoginService::Codex, yes }) => {
            return commands::login_codex(&home, yes).await.map(|_| Default::default());
        }
        Some(Command::Logout { service: LoginService::Codex }) => {
            return commands::logout_codex(&home).map(|_| Default::default());
        }
        Some(Command::Mcp { action: McpCmd::List }) => return commands::mcp_list(&home).await,
        Some(Command::Skills { action }) => return commands::skills(&home, action).map(|_| Default::default()),
        Some(Command::Docs { action }) => return commands::docs(&home, action).await.map(|_| Default::default()),
        _ => {}
    }
    home.ensure().with_context(|| format!("{} 를 만들 수 없습니다", home.root().display()))?;
    let store = Store::open(&home.state_db()).context("세션 저장소를 열 수 없습니다")?;
    if let Some(Command::Sessions { action }) = cli.command {
        return commands::sessions(&store, action).map(|_| Default::default());
    }

    let mut cfg = Config::load(&home)?;
    if cli.yolo {
        cfg.approvals.mode = ApprovalMode::Auto;
    }
    let provider = cli.provider.unwrap_or_else(|| cfg.model.provider.clone());
    let model = match cli.model {
        Some(m) => m,
        // 설정의 기본 모델이 다른 프로바이더용이면 Codex 에 보낼 수 없다.
        None if provider == "codex" && cfg.model.provider != "codex" => {
            anyhow::bail!("codex 프로바이더는 모델을 지정해야 합니다: kkotge -p codex -m <모델> (예: gpt-6-sol)")
        }
        None => cfg.model.name.clone(),
    };
    let secrets = Secrets::load(&home.env_path()).context(".env 를 읽을 수 없습니다")?;
    let mcp = Arc::new(commands::connect_mcp(&cfg, &home, &secrets).await);
    let runtime =
        Runtime { cfg, home, secrets, store: Some(store), approver: Arc::new(approver::TerminalApprover::new()), mcp };
    let opts = Options { provider, model, show_reasoning: cli.show_reasoning };

    if let Some(Command::Serve { port, host, approval_timeout }) = cli.command {
        return commands::serve(runtime, opts, std::net::SocketAddr::new(host, port), approval_timeout)
            .await
            .map(|_| Default::default());
    }

    if let Some(Command::Gateway) = cli.command {
        return commands::gateway(runtime, opts).await.map(|_| Default::default());
    }

    if let Some(q) = cli.query {
        return repl::one_shot(&runtime, &opts, cli.resume.as_deref(), q).await;
    }
    repl::interactive(&runtime, opts, cli.resume.as_deref()).await?;
    Ok(Default::default())
}
