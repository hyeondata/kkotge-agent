//! 대화 외 하위 명령: sessions, config, doctor, login/logout, mcp, skills, docs, serve, gateway.

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use kkotge_config::{Config, Home, Secrets};
use kkotge_core::Message;
use kkotge_providers::auth::{AuthSource, Credential};
use kkotge_store::Store;

use crate::render::{Style, usage_line};
use crate::{ConfigCmd, DocsCmd, SessionsCmd, SkillsCmd};

pub fn sessions(store: &Store, action: SessionsCmd) -> Result<()> {
    let st = Style::detect();
    match action {
        SessionsCmd::List { limit } => {
            let list = store.list(limit)?;
            if list.is_empty() {
                println!("저장된 세션이 없습니다");
            }
            for s in list {
                println!(
                    "{}  {}  {:>4}개  {}  {}",
                    st.bold(&s.id[..8]),
                    st.dim(&s.updated_at),
                    s.message_count,
                    st.cyan(&s.model),
                    s.title.as_deref().unwrap_or("(제목 없음)")
                );
            }
        }
        SessionsCmd::Show { id } => {
            let id = store.resolve_id(&id)?;
            let s = store.load(&id)?;
            println!("{} {}", st.bold(&s.meta.id), s.meta.title.as_deref().unwrap_or(""));
            println!("{}", st.dim(&format!("{} · {} · {}", s.meta.model, s.meta.cwd, usage_line(&s.meta.usage))));
            for m in &s.messages {
                match m {
                    Message::User { content } => println!("\n{}\n{content}", st.green("▌user")),
                    Message::Assistant { .. } => println!("\n{}\n{}", st.cyan("▌assistant"), m.text()),
                    Message::Tool { name, content, is_error, .. } => {
                        let short: String = content.chars().take(300).collect();
                        let tag = if *is_error {
                            st.red(&format!("▌{name} (오류)"))
                        } else {
                            st.dim(&format!("▌{name}"))
                        };
                        println!("{tag}\n{}", st.dim(&short));
                    }
                }
            }
        }
        SessionsCmd::Search { query, limit } => {
            let hits = store.search(&query, limit, None)?;
            if hits.is_empty() {
                println!("결과가 없습니다");
            }
            for h in hits {
                println!(
                    "{} {} {}\n  {}",
                    st.bold(&h.session_id[..8]),
                    st.dim(&h.role),
                    h.title.as_deref().unwrap_or(""),
                    h.snippet.replace('\n', " ")
                );
            }
        }
        SessionsCmd::Delete { id } => {
            let id = store.resolve_id(&id)?;
            if store.delete_session(&id)? {
                println!("삭제했습니다: {id}");
            }
        }
    }
    Ok(())
}

pub fn config(home: &Home, action: ConfigCmd) -> Result<()> {
    let path = home.config_path();
    match action {
        ConfigCmd::Path => println!("{}", path.display()),
        ConfigCmd::Show => {
            let cfg = Config::load(home)?;
            print!("{}", toml_string(&cfg)?);
        }
        ConfigCmd::Init { force } => {
            if path.exists() && !force {
                bail!("{} 가 이미 있습니다 (덮어쓰려면 --force)", path.display());
            }
            home.ensure()?;
            std::fs::write(&path, Config::template()).with_context(|| format!("{} 쓰기 실패", path.display()))?;
            println!("만들었습니다: {}", path.display());
        }
    }
    Ok(())
}

fn toml_string(cfg: &Config) -> Result<String> {
    Ok(toml::to_string_pretty(cfg)?)
}

pub async fn doctor(home: &Home) -> Result<ExitCode> {
    let st = Style::detect();
    let mut failed = false;
    let mut check = |ok: bool, what: &str, detail: String| {
        let mark = if ok { st.green("✓") } else { st.red("✗") };
        println!("{mark} {what} {}", st.dim(&detail));
        failed |= !ok;
    };

    check(true, "데이터 디렉터리", home.root().display().to_string());
    let cfg = match Config::load(home) {
        Ok(c) => {
            let note =
                if home.config_path().exists() { "읽음" } else { "없음, 기본값 사용 (kkotge config init)" };
            check(true, "설정 파일", format!("{} ({note})", home.config_path().display()));
            c
        }
        Err(e) => {
            check(false, "설정 파일", e.to_string());
            return Ok(ExitCode::FAILURE);
        }
    };
    let secrets = Secrets::load(&home.env_path()).unwrap_or_else(|_| Secrets::from_map(Default::default()));
    let secrets_for_web = secrets.clone();

    match cfg.provider(&cfg.model.provider) {
        Ok(p) => {
            check(true, "프로바이더", format!("{} ({}, {})", p.name, p.api.as_str(), p.base_url));
            check(true, "모델", format!("{} (컨텍스트 {} 토큰)", cfg.model.name, cfg.context_window(&p)));
            if let Some(fb) = &p.server_fallbacks {
                check(true, "서버 측 폴백", format!("켜짐 ({fb}): 과부하 시 서버가 다른 모델로 응답할 수 있음"));
            }
            if p.api == kkotge_config::ApiKind::CodexResponses {
                let path = home.codex_auth_path();
                match kkotge_providers::codex_auth::CodexAuth::load(&path) {
                    Some(t) => check(true, "인증", format!("ChatGPT 로그인: {}", t.describe())),
                    None => check(false, "인증", "ChatGPT 로그인 없음: kkotge login codex".into()),
                }
            } else {
                match AuthSource::new(&p, secrets).resolve().await {
                    Ok(Credential::ApiKey(_)) => check(true, "인증", "API 키".into()),
                    Ok(Credential::Bearer(_)) => check(true, "인증", "Bearer 토큰".into()),
                    Ok(Credential::None) => check(true, "인증", "필요 없음".into()),
                    Err(e) => check(false, "인증", e.to_string()),
                }
            }
        }
        Err(e) => check(false, "프로바이더", e.to_string()),
    }

    if cfg.tools.enabled.iter().any(|t| t == "web") {
        match kkotge_tools::web::describe_search_backend(&kkotge_tools::web::WebEnv::new(cfg.web.clone(), secrets_for_web)) {
            Ok(desc) => check(true, "웹 검색", desc),
            // 검색 백엔드가 없어도 web_fetch 는 동작하므로 실패로 치지 않는다.
            Err(_) => println!(
                "{} 웹 검색 {}",
                st.yellow("!"),
                st.dim(
                    "백엔드 없음: [web] builtin_engines 를 켜거나 TAVILY_API_KEY, BRAVE_SEARCH_API_KEY, [web] searxng_url 중 하나를 설정 (web_fetch 는 동작)"
                )
            ),
        }
    }

    match Store::open(&home.state_db()) {
        Ok(s) => {
            check(true, "세션 저장소", format!("{} (세션 {}개)", home.state_db().display(), s.list(10_000)?.len()))
        }
        Err(e) => check(false, "세션 저장소", e.to_string()),
    }
    let bash = std::process::Command::new("bash").arg("--version").output().is_ok_and(|o| o.status.success());
    check(
        bash,
        "bash",
        if bash {
            "terminal 도구 사용 가능".into()
        } else {
            "없음: terminal 도구가 동작하지 않음".into()
        },
    );

    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

pub async fn docs(home: &Home, action: DocsCmd) -> Result<()> {
    use kkotge_docs::{Library, Progress, Source};
    let lib = Library::new(home.docs_dir());
    let names: Vec<String> = match action {
        DocsCmd::List => {
            println!("{}", kkotge_tools::docs::list_text(&lib).map_err(|e| anyhow::anyhow!(e.0))?);
            return Ok(());
        }
        DocsCmd::Search { query, source, limit } => {
            let out = kkotge_tools::docs::search_text(&lib, &query, source.as_deref(), limit.clamp(1, 100))
                .map_err(|e| anyhow::anyhow!(e.0))?;
            println!("{out}");
            return Ok(());
        }
        DocsCmd::Remove { name } => {
            lib.remove(&name)?;
            println!("`{name}` 를 지웠습니다");
            return Ok(());
        }
        DocsCmd::Add { name, url, prefix, max_pages, max_depth, no_crawl } => {
            let mut src = Source::new(&name, &url)?;
            src.prefix = prefix;
            src.max_pages = max_pages.max(1);
            src.max_depth = max_depth;
            lib.upsert(src)?;
            println!("`{name}` 등록: {url}");
            if no_crawl {
                return Ok(());
            }
            vec![name]
        }
        DocsCmd::Update { name: Some(n) } => vec![n],
        DocsCmd::Update { name: None } => lib.sources()?.into_iter().map(|s| s.name).collect(),
    };
    if names.is_empty() {
        println!("등록된 문서 출처가 없습니다 (kkotge docs add <이름> <URL>)");
        return Ok(());
    }

    let cfg = Config::load(home)?;
    let secrets = Secrets::load(&home.env_path()).unwrap_or_else(|_| Secrets::from_map(Default::default()));
    let env = kkotge_tools::web::WebEnv::new(cfg.web.clone(), secrets);
    let cancel = tokio_util::sync::CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    let st = Style::detect();
    let mut failed = false;
    for name in names {
        println!("{} 크롤링 중...", st.dim(&name));
        let progress = |p: Progress| match p {
            Progress::Fetched { url, done, queued } => eprintln!("  [{done}, 대기 {queued}] {url}"),
            Progress::Failed { url, error } => eprintln!("  {} {url}: {error}", st.red("✗")),
        };
        match lib.update(&env, &name, &cancel, kkotge_tools::docs::CRAWL_DELAY, &progress).await {
            Ok(r) => println!(
                "{} {name}: {}개 페이지 색인 (실패 {}, robots.txt 로 건너뜀 {}{})",
                st.green("✓"),
                r.pages.len(),
                r.failed,
                r.skipped_by_robots,
                if r.cancelled { ", 중단되어 일부만" } else { "" }
            ),
            Err(e) => {
                failed = true;
                println!("{} {e}", st.red("✗"));
            }
        }
        if cancel.is_cancelled() {
            break;
        }
    }
    if failed {
        bail!("일부 출처를 크롤링하지 못했습니다");
    }
    Ok(())
}

const CODEX_WARNING: &str = "\
ChatGPT 구독 로그인 (Codex 백엔드)

  - OpenAI 가 외부 도구에서 ChatGPT 로그인을 쓰는 것을 공식 허용한다는 문서는 없습니다.
    계정 제한 등 위험은 사용자 책임입니다. 안정적으로 쓰려면 OPENAI_API_KEY 를 권장합니다.
  - kkotge 는 요청에 자기 이름(originator: kkotge-agent)을 밝히고, Codex CLI 로 위장하지 않습니다.
  - 사용량은 ChatGPT 요금제 한도에서 차감됩니다.
  - 토큰은 {path} (권한 0600) 에 저장되며 Codex CLI 의 로그인과는 따로 관리됩니다.";

pub async fn login_codex(home: &Home, yes: bool) -> Result<()> {
    use kkotge_providers::codex_auth::{CodexAuth, DeviceLogin};
    use std::io::{BufRead, IsTerminal, Write};
    let st = Style::detect();
    let path = home.codex_auth_path();
    println!("{}\n", CODEX_WARNING.replace("{path}", &path.display().to_string()));
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("확인이 필요합니다. 내용에 동의하면 --yes 를 붙여 다시 실행하세요");
        }
        print!("계속할까요? [y/N] ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            println!("취소했습니다");
            return Ok(());
        }
    }
    let login = DeviceLogin::default();
    let code = login.start().await.map_err(anyhow::Error::msg)?;
    println!("\n1. 브라우저에서 열기: {}", st.bold(&code.verification_url));
    println!("2. 코드 입력: {}\n", st.bold(&code.user_code));
    println!("{}", st.dim("로그인을 기다리는 중... (Ctrl+C 로 취소)"));
    let cancel = tokio_util::sync::CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    let tokens = login.wait(&code, &cancel).await.map_err(anyhow::Error::msg)?;
    CodexAuth::save(&path, &tokens).with_context(|| format!("{} 에 저장할 수 없습니다", path.display()))?;
    println!("{} 로그인했습니다: {}", st.green("✓"), tokens.describe());
    println!("사용: kkotge -p codex -m <모델>   (기본으로 쓰려면 config.toml 의 [model] provider = \"codex\")");
    Ok(())
}

pub fn logout_codex(home: &Home) -> Result<()> {
    let path = home.codex_auth_path();
    match std::fs::remove_file(&path) {
        Ok(()) => println!("ChatGPT 로그인 토큰을 지웠습니다 ({})", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("저장된 ChatGPT 로그인이 없습니다"),
        Err(e) => return Err(e).with_context(|| format!("{} 를 지울 수 없습니다", path.display())),
    }
    Ok(())
}

/// 툴셋 `mcp` 가 켜져 있고 서버가 있으면 연결한다. 실패한 서버는 경고만 하고 계속한다.
pub async fn connect_mcp(cfg: &Config, home: &Home, secrets: &Secrets) -> kkotge_mcp::McpHub {
    let enabled = cfg.tools.enabled.iter().any(|t| t == "mcp");
    if !enabled || cfg.mcp.servers.values().all(|s| !s.enabled) {
        return Default::default();
    }
    let hub = kkotge_mcp::McpHub::connect(&cfg.mcp, secrets, Some(&home.logs_dir())).await;
    let st = Style::detect();
    for r in hub.reports() {
        if let kkotge_mcp::ServerStatus::Failed(e) = &r.status {
            eprintln!("{} MCP 서버 `{}` 연결 실패: {e} {}", st.red("!"), r.name, st.dim("(kkotge mcp list)"));
        }
    }
    hub
}

pub async fn mcp_list(home: &Home) -> Result<ExitCode> {
    use kkotge_mcp::ServerStatus;
    let st = Style::detect();
    let cfg = Config::load(home)?;
    if cfg.mcp.servers.is_empty() {
        println!("설정된 MCP 서버가 없습니다. {} 에 [mcp.servers.<이름>] 을 추가하세요", home.config_path().display());
        return Ok(ExitCode::SUCCESS);
    }
    if !cfg.tools.enabled.iter().any(|t| t == "mcp") {
        println!("{}", st.dim("참고: [tools] enabled 에 \"mcp\" 가 없어 대화에서는 MCP 도구를 쓰지 않습니다"));
    }
    let secrets = Secrets::load(&home.env_path()).unwrap_or_else(|_| Secrets::from_map(Default::default()));
    let hub = kkotge_mcp::McpHub::connect(&cfg.mcp, &secrets, Some(&home.logs_dir())).await;
    let mut failed = false;
    for r in hub.reports() {
        match &r.status {
            ServerStatus::Connected { server, tools } => {
                println!(
                    "{} {} {} {}",
                    st.green("✓"),
                    st.bold(&r.name),
                    st.dim(&r.transport),
                    st.dim(&format!("({server}, 도구 {tools}개)"))
                );
                for t in &r.tool_names {
                    println!("    {}", kkotge_mcp::wire_name(&r.name, t));
                }
            }
            ServerStatus::Failed(e) => {
                failed = true;
                println!("{} {} {} {e}", st.red("✗"), st.bold(&r.name), st.dim(&r.transport));
            }
            ServerStatus::Disabled => println!("- {} {}", r.name, st.dim("(enabled = false)")),
        }
    }
    if failed {
        println!("{}", st.dim(&format!("stdio 서버의 stderr 는 {} 에 남습니다", home.logs_dir().display())));
    }
    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

pub fn skills(home: &Home, action: SkillsCmd) -> Result<()> {
    use kkotge_tools::skills;
    let st = Style::detect();
    let cfg = Config::load(home)?;
    let cwd = std::env::current_dir()?;
    match action {
        SkillsCmd::List => {
            let all = skills::discover(home, &cwd, &cfg.skills);
            if all.is_empty() {
                println!(
                    "스킬이 없습니다. {}/<이름>/SKILL.md 를 만들거나 대화 중에 만들어 달라고 하세요",
                    home.skills_dir().display()
                );
            }
            for s in &all {
                println!("{} {} {}", st.bold(&s.name), st.dim(&format!("[{}]", s.scope.label())), s.description);
            }
            if !cfg.tools.enabled.iter().any(|t| t == "skills") {
                println!("{}", st.dim("참고: [tools] enabled 에 \"skills\" 가 없어 대화에서는 스킬을 쓰지 않습니다"));
            }
        }
        SkillsCmd::Show { name } => {
            let s =
                skills::find(home, &cwd, &cfg.skills, &name).with_context(|| format!("스킬 `{name}` 이 없습니다"))?;
            println!("{}", st.dim(&s.dir.display().to_string()));
            println!("{}", std::fs::read_to_string(s.skill_md())?);
        }
    }
    Ok(())
}

pub async fn serve(
    runtime: kkotge_agent::Runtime,
    opts: crate::Options,
    addr: std::net::SocketAddr,
    approval_timeout_secs: u64,
) -> Result<()> {
    use std::sync::Arc;
    let st = Style::detect();
    let agent = Arc::new(runtime.agent(&opts.provider, &opts.model)?);
    let cwd = std::env::current_dir()?;
    let sopts = kkotge_server::ServerOptions {
        addr,
        provider: opts.provider.clone(),
        model: opts.model.clone(),
        cwd: cwd.clone(),
        token: None,
        approval_timeout: std::time::Duration::from_secs(approval_timeout_secs),
    };
    let state = kkotge_server::AppState::new(Arc::new(runtime), agent, &sopts);
    if !addr.ip().is_loopback() {
        eprintln!(
            "{}",
            st.yellow("⚠ 루프백이 아닌 주소입니다. 토큰을 가진 사람은 이 컴퓨터에서 명령을 실행할 수 있습니다. HTTPS 가 아니므로 토큰이 평문으로 오갑니다.")
        );
    }
    kkotge_server::serve(state, addr, |url| {
        println!("🦀 kkotge 웹 UI: {}", st.bold(&url));
        println!(
            "{}",
            st.dim(&format!(
                "모델 {}:{} · 작업 디렉터리 {} · Ctrl+C 로 종료",
                opts.provider,
                opts.model,
                cwd.display()
            ))
        );
        println!("{}", st.dim("이 주소의 토큰은 셸 명령 실행 권한과 같습니다. 다른 사람과 공유하지 마세요."));
    })
    .await
    .with_context(|| format!("{addr} 에서 서버를 열 수 없습니다"))?;
    Ok(())
}

pub async fn gateway(runtime: kkotge_agent::Runtime, opts: crate::Options) -> Result<()> {
    use std::sync::Arc;
    let st = Style::detect();
    let agent = Arc::new(runtime.agent(&opts.provider, &opts.model)?);
    let cwd = match &runtime.cfg.gateway.cwd {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let config_path = runtime.home.config_path();
    let mut gw = kkotge_gateway::Gateway::new(Arc::new(runtime), agent, &opts.provider, &opts.model, cwd.clone());
    gw.add_configured_platforms()?;
    let names = gw.platform_names();
    if names.is_empty() {
        anyhow::bail!(
            "켜진 플랫폼이 없습니다. {} 의 [gateway.telegram] 또는 [gateway.slack] 에 enabled = true 를 넣으세요",
            config_path.display()
        );
    }
    for p in gw.platforms_without_users() {
        eprintln!(
            "{}",
            st.yellow(&format!(
                "⚠ {p}: allowed_users 가 비어 있어 모든 사용자를 거부합니다. 봇에 말을 걸면 답장에 ID 가 나오니 설정에 추가하세요"
            ))
        );
    }
    println!("🦀 kkotge 게이트웨이: {}", st.bold(&names.join(", ")));
    println!(
        "{}",
        st.dim(&format!("모델 {}:{} · 작업 디렉터리 {} · Ctrl+C 로 종료", opts.provider, opts.model, cwd.display()))
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        c.cancel();
    });
    Arc::new(gw).run(cancel).await
}
