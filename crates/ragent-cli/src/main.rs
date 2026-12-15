//! `ragent`: 터미널 AI 에이전트.

mod approver;
mod commands;
mod render;
mod repl;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use ragent_agent::Runtime;
use ragent_config::{ApprovalMode, Config, Home, Secrets};
use ragent_store::Store;

#[derive(Parser)]
#[command(name = "ragent", version, about = "Rust 로 만든 터미널 AI 에이전트")]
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
    /// 데이터 디렉터리 (기본: $RAGENT_HOME 또는 ~/.ragent).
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
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("RAGENT_LOG").unwrap_or_else(|_| "warn".into()),
        )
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
    let model = cli.model.unwrap_or_else(|| cfg.model.name.clone());
    let secrets = Secrets::load(&home.env_path()).context(".env 를 읽을 수 없습니다")?;
    let runtime = Runtime {
        cfg,
        home,
        secrets,
        store: Some(store),
        approver: Arc::new(approver::TerminalApprover::new()),
    };
    let opts = Options { provider, model, show_reasoning: cli.show_reasoning };

    if let Some(q) = cli.query {
        return repl::one_shot(&runtime, &opts, cli.resume.as_deref(), q).await;
    }
    repl::interactive(&runtime, opts, cli.resume.as_deref()).await?;
    Ok(Default::default())
}
