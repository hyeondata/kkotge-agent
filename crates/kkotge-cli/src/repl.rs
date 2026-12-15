//! 대화형 REPL 과 단발 실행.

use std::process::ExitCode;

use anyhow::Result;
use kkotge_agent::{Agent, Runtime, Session, TurnOutcome};
use kkotge_config::ApprovalMode;
use kkotge_core::Message;
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::Options;
use crate::render::{self, Style, usage_line};

const HELP: &str = "\
/help              이 도움말
/new               새 세션 시작
/model [p:]이름    모델 바꾸기 (예: /model claude-sonnet-5-5, /model openai:gpt-5)
/tools             사용 가능한 도구
/history           현재 대화 요약
/resume <ID|last>  저장된 세션 이어가기
/compress          지금 대화를 압축
/usage             이 세션의 토큰 사용량
/yolo              승인 모드 전환 (manual ↔ auto)
/skills            스킬 목록
/<스킬> [요청]     스킬을 직접 실행 (예: /deploy staging 에 배포)
/quit              종료
여러 줄 입력: 줄 끝에 \\ 를 붙이면 다음 줄로 이어집니다. 실행 중 Ctrl+C 는 이번 턴만 중단합니다.";

/// 턴 하나를 실행한다. 실행 중 Ctrl+C 는 이 턴을 중단시킨다.
async fn turn(agent: &Agent, session: &mut Session, input: String, show_reasoning: bool) -> Result<TurnOutcome> {
    let (tx, rx) = mpsc::unbounded_channel();
    let renderer = tokio::spawn(render::render(rx, show_reasoning));
    let cancel = CancellationToken::new();
    let watcher = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        })
    };
    let result = agent.run_turn(session, input, &tx, &cancel).await;
    watcher.abort();
    drop(tx);
    let _ = renderer.await;
    if matches!(result, Ok(TurnOutcome::Interrupted)) {
        eprintln!("{}", Style::detect().yellow("⏹ 중단했습니다"));
    }
    Ok(result?)
}

async fn open_session(runtime: &Runtime, agent: &Agent, resume: Option<&str>) -> Result<Session> {
    Ok(match resume {
        Some(id) => runtime.resume_session(id).await?,
        None => runtime.new_session(agent, std::env::current_dir()?).await?,
    })
}

pub async fn one_shot(runtime: &Runtime, opts: &Options, resume: Option<&str>, query: String) -> Result<ExitCode> {
    let agent = runtime.agent(&opts.provider, &opts.model)?;
    let mut session = open_session(runtime, &agent, resume).await?;
    let outcome = turn(&agent, &mut session, query, opts.show_reasoning).await?;
    eprintln!("{}", Style::detect().dim(&format!("세션 {}", &session.id[..8])));
    Ok(if outcome == TurnOutcome::Completed { ExitCode::SUCCESS } else { ExitCode::from(2) })
}

fn split_model(arg: &str, current_provider: &str) -> (String, String) {
    match arg.split_once(':') {
        Some((p, m)) if !p.is_empty() && !p.contains('/') => (p.to_string(), m.to_string()),
        _ => (current_provider.to_string(), arg.to_string()),
    }
}

pub async fn interactive(runtime: &Runtime, mut opts: Options, resume: Option<&str>) -> Result<()> {
    let st = Style::detect();
    let mut agent = runtime.agent(&opts.provider, &opts.model)?;
    let mut session = open_session(runtime, &agent, resume).await?;
    let mut rl = DefaultEditor::new()?;
    let history = runtime.home.history_path();
    let _ = rl.load_history(&history);

    println!(
        "{} {} · {} · 세션 {}{}",
        st.bold("kkotge"),
        st.dim(env!("CARGO_PKG_VERSION")),
        st.cyan(&format!("{}:{}", opts.provider, opts.model)),
        &session.id[..8],
        if resume.is_some() {
            format!(" (메시지 {}개 이어감)", session.conversation.len())
        } else {
            String::new()
        }
    );
    println!("{}", st.dim("/help 로 명령 보기, Ctrl+D 로 종료"));

    loop {
        let mut input = String::new();
        let mut prompt = format!("{} ", st.green("❯"));
        loop {
            let line = tokio::task::block_in_place(|| rl.readline(&prompt));
            match line {
                Ok(l) => {
                    if let Some(stripped) = l.strip_suffix('\\') {
                        input.push_str(stripped);
                        input.push('\n');
                        prompt = "  ".into();
                        continue;
                    }
                    input.push_str(&l);
                    break;
                }
                Err(ReadlineError::Interrupted) => {
                    input.clear();
                    break;
                }
                Err(ReadlineError::Eof) => {
                    let _ = rl.save_history(&history);
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
        let input = input.trim().to_string();
        if input.is_empty() {
            continue;
        }
        let _ = rl.add_history_entry(&input);

        if let Some(cmd) = input.strip_prefix('/') {
            let (name, arg) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
            let arg = arg.trim();
            match name {
                "help" | "h" | "?" => println!("{HELP}"),
                "quit" | "exit" | "q" => break,
                "new" => {
                    session = runtime.new_session(&agent, std::env::current_dir()?).await?;
                    println!("새 세션 {}", &session.id[..8]);
                }
                "model" => {
                    if arg.is_empty() {
                        println!("현재 모델: {}:{}", opts.provider, opts.model);
                        continue;
                    }
                    let (p, m) = split_model(arg, &opts.provider);
                    match runtime.agent(&p, &m) {
                        Ok(a) => {
                            agent = a;
                            if let Some(store) = &runtime.store {
                                let _ = store.set_model(&session.id, &p, &m);
                            }
                            println!("모델을 {p}:{m} 로 바꿨습니다");
                            (opts.provider, opts.model) = (p, m);
                        }
                        Err(e) => println!("{}", st.red(&format!("모델을 바꿀 수 없습니다: {e}"))),
                    }
                }
                "tools" => {
                    for spec in agent.tools.specs() {
                        let first = spec.description.lines().next().unwrap_or("");
                        println!("  {} {}", st.bold(&spec.name), st.dim(first));
                    }
                }
                "history" => {
                    for m in session.conversation.messages() {
                        let text = m.text().replace('\n', " ");
                        let short: String = text.chars().take(100).collect();
                        let who = match m {
                            Message::User { .. } => st.green("user"),
                            Message::Assistant { .. } => st.cyan("assistant"),
                            Message::Tool { name, .. } => st.dim(&format!("tool:{name}")),
                        };
                        println!("{who} {short}");
                    }
                }
                "resume" => {
                    let id = if arg.is_empty() { "last" } else { arg };
                    match runtime.resume_session(id).await {
                        Ok(s) => {
                            session = s;
                            println!(
                                "세션 {} 을 이어갑니다 (메시지 {}개)",
                                &session.id[..8],
                                session.conversation.len()
                            );
                        }
                        Err(e) => println!("{}", st.red(&e.to_string())),
                    }
                }
                "compress" => {
                    let (tx, rx) = mpsc::unbounded_channel();
                    let r = tokio::spawn(render::render(rx, false));
                    let done = agent.maybe_compress(&mut session, &tx, &CancellationToken::new(), true).await;
                    drop(tx);
                    let _ = r.await;
                    match done {
                        Ok(true) => {}
                        Ok(false) => println!("압축할 만큼 대화가 길지 않습니다"),
                        Err(e) => println!("{}", st.red(&e.to_string())),
                    }
                }
                "usage" => println!("{}", usage_line(&session.usage)),
                "yolo" => {
                    let gate = &session.tools.gate;
                    let next =
                        if gate.mode() == ApprovalMode::Auto { ApprovalMode::Manual } else { ApprovalMode::Auto };
                    gate.set_mode(next);
                    println!("승인 모드: {next:?}");
                }
                "skills" => {
                    let all = kkotge_tools::skills::discover(&runtime.home, &session.tools.cwd(), &runtime.cfg.skills);
                    if all.is_empty() {
                        println!("스킬이 없습니다 ({})", runtime.home.skills_dir().display());
                    }
                    for s in all {
                        println!("  {} {}", st.bold(&format!("/{}", s.name)), st.dim(&s.description));
                    }
                }
                _ => {
                    let skill = runtime
                        .cfg
                        .tools
                        .enabled
                        .iter()
                        .any(|t| t == "skills")
                        .then(|| {
                            kkotge_tools::skills::find(&runtime.home, &session.tools.cwd(), &runtime.cfg.skills, name)
                        })
                        .flatten();
                    let Some(skill) = skill else {
                        println!("알 수 없는 명령 /{name}. /help 를 보세요");
                        continue;
                    };
                    match kkotge_tools::skills::invocation_message(&skill, arg) {
                        Ok(msg) => {
                            println!("{}", st.dim(&format!("스킬 {} 실행", skill.name)));
                            if let Err(e) = turn(&agent, &mut session, msg, opts.show_reasoning).await {
                                println!("{}", st.red(&format!("오류: {e}")));
                            }
                        }
                        Err(e) => println!("{}", st.red(&format!("스킬을 읽을 수 없습니다: {e}"))),
                    }
                }
            }
            continue;
        }

        if let Err(e) = turn(&agent, &mut session, input, opts.show_reasoning).await {
            println!("{}", st.red(&format!("오류: {e}")));
        }
    }
    let _ = rl.save_history(&history);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::split_model;

    #[test]
    fn model_argument_parsing() {
        assert_eq!(split_model("openai:gpt-5", "anthropic"), ("openai".into(), "gpt-5".into()));
        assert_eq!(split_model("claude-sonnet-5-5", "anthropic"), ("anthropic".into(), "claude-sonnet-5-5".into()));
        // OpenRouter 모델 이름의 콜론(:free 등)은 프로바이더로 보지 않는다.
        assert_eq!(
            split_model("meta-llama/llama-4:free", "openrouter"),
            ("openrouter".into(), "meta-llama/llama-4:free".into())
        );
    }
}
