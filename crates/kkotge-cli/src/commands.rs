//! 대화 외 하위 명령: sessions, config, doctor.

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use kkotge_config::{Config, Home, Secrets};
use kkotge_core::Message;
use kkotge_providers::auth::{AuthSource, Credential};
use kkotge_store::Store;

use crate::render::{Style, usage_line};
use crate::{ConfigCmd, SessionsCmd};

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
            match AuthSource::new(&p, secrets).resolve().await {
                Ok(Credential::ApiKey(_)) => check(true, "인증", "API 키".into()),
                Ok(Credential::Bearer(_)) => check(true, "인증", "Bearer 토큰".into()),
                Ok(Credential::None) => check(true, "인증", "필요 없음".into()),
                Err(e) => check(false, "인증", e.to_string()),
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
