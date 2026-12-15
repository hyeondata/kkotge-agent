//! 시스템 프롬프트 조립.
//!
//! 순서는 바뀌지 않는 것 → 프로젝트 맥락 → 세션마다 다른 것. 세션 시작 때 한 번 만들고
//! 대화가 끝날 때까지 바이트 단위로 고정한다 (프롬프트 캐시 접두 보존). 기억(MEMORY.md 등)을
//! 대화 도중 고쳐도 다음 세션부터 반영된다.

use std::path::Path;

use kkotge_config::{Config, Home};

const DEFAULT_IDENTITY: &str = "\
You are kkotge-agent, a capable software and data engineering assistant running in the user's terminal. \
You can read and edit files, run shell commands, and keep notes across sessions using your tools.

Work style:
- Understand the request, inspect the relevant files before changing them, then make focused changes.
- Prefer the dedicated file tools (read_file, write_file, patch, search_files) over shell equivalents.
- After changing code, run the project's build or tests when that is practical, and report the actual result.
- For multi-step work, keep a todo_list and update it as you go.
- If a command is refused or a tool fails, read the error and adjust instead of repeating the same call.
- Save durable facts about the environment or the user's preferences with the memory tool; don't save one-off details or secrets.
- Answer in the language the user writes in. Be concise and concrete.
- For a large independent sub-task (broad research, a separate module, a long investigation), you can hand it to a \
subagent with delegate_task; it works in its own context and returns only a summary.";

/// 하위 에이전트 정체성. 사용자의 SOUL.md 대신 쓴다 (하위 에이전트는 사용자와 대화하지 않는다).
const SUBAGENT_IDENTITY: &str = "\
You are a subagent of kkotge-agent. Another agent delegated one task to you; the user does not see your messages, \
only your final reply, which goes back to that agent.

Work style:
- Do exactly the delegated task with your tools. Inspect before changing; don't expand the scope.
- You can't ask questions. If something is ambiguous, make a reasonable choice and say so in the report.
- When done, reply with a concise report: what you did, the key findings or results (with file paths, commands and \
their actual outcome), and anything left unresolved. Don't claim something worked unless you verified it.";

#[derive(Clone, Debug, Default)]
pub struct PromptInputs {
    /// `SOUL.md` 가 있으면 기본 정체성 대신 쓴다.
    pub soul: Option<String>,
    /// (파일 이름, 내용)
    pub project_files: Vec<(String, String)>,
    pub memory: Option<String>,
    pub user_profile: Option<String>,
    /// 스킬 목록 ([`kkotge_tools::skills::index_prompt`]).
    pub skills: Option<String>,
    pub cwd: String,
    pub os: String,
    pub date: String,
    pub git_branch: Option<String>,
}

pub fn build_system_prompt(i: &PromptInputs) -> String {
    let mut out = String::new();
    out.push_str(i.soul.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_IDENTITY));

    for (name, body) in &i.project_files {
        out.push_str(&format!("\n\n<project_instructions file=\"{name}\">\n{}\n</project_instructions>", body.trim()));
    }
    if let Some(m) = &i.memory {
        out.push_str(&format!(
            "\n\n<memory>\nNotes you saved in earlier sessions (environment and project facts):\n{m}\n</memory>"
        ));
    }
    if let Some(u) = &i.user_profile {
        out.push_str(&format!("\n\n<user_profile>\nWhat you know about the user:\n{u}\n</user_profile>"));
    }
    if let Some(sk) = &i.skills {
        out.push_str(&format!("\n\n<skills>\n{sk}\n</skills>"));
    }
    out.push_str("\n\n<environment>\n");
    out.push_str(&format!("working_directory: {}\n", i.cwd));
    if let Some(b) = &i.git_branch {
        out.push_str(&format!("git_branch: {b}\n"));
    }
    out.push_str(&format!("os: {}\nsession_date: {}\n</environment>", i.os, i.date));
    out
}

/// 하위 에이전트용: 같은 프로젝트 지침·스킬·환경, 다른 정체성, 장기 기억·사용자 정보는 넣지 않는다.
pub fn build_subagent_prompt(i: &PromptInputs) -> String {
    build_system_prompt(&PromptInputs {
        soul: Some(SUBAGENT_IDENTITY.to_string()),
        memory: None,
        user_profile: None,
        ..i.clone()
    })
}

/// 디스크에서 프롬프트 재료를 모은다.
pub fn gather(home: &Home, cfg: &Config, cwd: &Path) -> PromptInputs {
    let read = |p: &Path| std::fs::read_to_string(p).ok().filter(|s| !s.trim().is_empty());
    let mut project_files = Vec::new();
    if cfg.context.load_project_files {
        for name in &cfg.context.project_files {
            if let Some(body) = read(&cwd.join(name)) {
                let body =
                    kkotge_tools::head_tail(&body, cfg.context.max_file_chars, " 파일이 길어 가운데를 생략했습니다");
                project_files.push((name.clone(), body));
            }
        }
    }
    let (memory, user_profile) = if cfg.memory.enabled { kkotge_tools::memory::snapshot(home) } else { (None, None) };
    let skills = if cfg.tools.enabled.iter().any(|t| t == "skills") {
        let all = kkotge_tools::skills::discover(home, cwd, &cfg.skills);
        kkotge_tools::skills::index_prompt(&all, cfg.skills.max_description_chars)
    } else {
        None
    };
    PromptInputs {
        soul: read(&home.soul_path()),
        project_files,
        memory,
        user_profile,
        skills,
        cwd: cwd.display().to_string(),
        os: format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
        date: chrono::Local::now().format("%Y-%m-%d").to_string(),
        git_branch: git_branch(cwd),
    }
}

fn git_branch(cwd: &Path) -> Option<String> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let head = d.join(".git").join("HEAD");
        if let Ok(text) = std::fs::read_to_string(&head) {
            let t = text.trim();
            return Some(t.strip_prefix("ref: refs/heads/").unwrap_or(&t[..t.len().min(12)]).to_string());
        }
        dir = d.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_is_deterministic_and_ordered() {
        let i = PromptInputs {
            project_files: vec![("AGENTS.md".into(), "use cargo".into())],
            memory: Some("db is postgres".into()),
            user_profile: Some("prefers Korean".into()),
            cwd: "/w".into(),
            os: "linux".into(),
            date: "2026-12-15".into(),
            ..Default::default()
        };
        let a = build_system_prompt(&i);
        assert_eq!(a, build_system_prompt(&i));
        let pos = |s: &str| a.find(s).unwrap();
        assert!(pos("kkotge-agent") < pos("use cargo"));
        assert!(pos("use cargo") < pos("db is postgres"));
        assert!(pos("prefers Korean") < pos("working_directory: /w"));
    }

    #[test]
    fn skills_block_and_subagent_prompt() {
        let i = PromptInputs {
            soul: Some("I am Zed.".into()),
            memory: Some("secret-ish note".into()),
            skills: Some("- deploy: 배포".into()),
            cwd: "/w".into(),
            ..Default::default()
        };
        let main = build_system_prompt(&i);
        assert!(main.find("<skills>").unwrap() < main.find("<environment>").unwrap());
        let sub = build_subagent_prompt(&i);
        assert!(sub.starts_with("You are a subagent"));
        assert!(sub.contains("- deploy: 배포") && sub.contains("working_directory: /w"));
        assert!(!sub.contains("I am Zed.") && !sub.contains("secret-ish note"));
    }

    #[test]
    fn soul_replaces_default_identity() {
        let i = PromptInputs { soul: Some("I am Zed.".into()), ..Default::default() };
        let p = build_system_prompt(&i);
        assert!(p.starts_with("I am Zed."));
        assert!(!p.contains("kkotge-agent, a capable"));
    }
}
