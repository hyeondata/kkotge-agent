//! 스킬: 필요할 때 읽어 따르는 작업 지침 묶음.
//!
//! 스킬 하나는 디렉터리 하나다: `<이름>/SKILL.md` (앞머리에 `name`, `description`) 와 선택적인
//! 참고 파일(`references/`, `templates/`, `scripts/` 등). 시스템 프롬프트에는 이름과 설명만 넣고,
//! 모델이 `skill_view` 로 본문을 읽는다 (필요한 것만 컨텍스트에 올림).
//!
//! 찾는 순서 (같은 이름이면 앞이 이긴다): 프로젝트 `.kkotge/skills/` → 사용자 `~/.kkotge/skills/`
//! → 설정의 `extra_dirs`. `skill_manage` 는 사용자 디렉터리에만 쓴다.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use kkotge_config::{Home, SkillsConfig};
use kkotge_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolResult, truncate_chars};

pub const SKILL_FILE: &str = "SKILL.md";
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 1024;
const MAX_SKILL_BYTES: usize = 200_000;
const MAX_LISTED_FILES: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Project,
    User,
    Extra,
}

impl Scope {
    pub fn label(self) -> &'static str {
        match self {
            Scope::Project => "프로젝트",
            Scope::User => "사용자",
            Scope::Extra => "추가",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
    pub scope: Scope,
}

impl Skill {
    pub fn skill_md(&self) -> PathBuf {
        self.dir.join(SKILL_FILE)
    }
}

/// 스킬을 찾을 디렉터리들 (우선순위 순).
pub fn roots(home: &Home, cwd: &Path, cfg: &SkillsConfig) -> Vec<(Scope, PathBuf)> {
    let mut out = Vec::new();
    if cfg.load_project {
        let project = cwd.join(".kkotge").join("skills");
        // 작업 디렉터리가 홈 디렉터리면 프로젝트 경로와 사용자 경로가 같을 수 있다.
        if project != home.skills_dir() {
            out.push((Scope::Project, project));
        }
    }
    out.push((Scope::User, home.skills_dir()));
    out.extend(cfg.extra_dirs.iter().map(|d| (Scope::Extra, d.clone())));
    out
}

/// 모든 스킬. 이름순, 같은 이름은 우선순위가 높은 것 하나만.
pub fn discover(home: &Home, cwd: &Path, cfg: &SkillsConfig) -> Vec<Skill> {
    let mut found: BTreeMap<String, Skill> = BTreeMap::new();
    for (scope, root) in roots(home, cwd, cfg) {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        dirs.sort();
        for dir in dirs {
            let Some(skill) = load(&dir, scope) else { continue };
            found.entry(skill.name.clone()).or_insert(skill);
        }
    }
    found.into_values().collect()
}

pub fn find(home: &Home, cwd: &Path, cfg: &SkillsConfig, name: &str) -> Option<Skill> {
    discover(home, cwd, cfg).into_iter().find(|s| s.name == name)
}

fn load(dir: &Path, scope: Scope) -> Option<Skill> {
    let text = std::fs::read_to_string(dir.join(SKILL_FILE)).ok()?;
    let dir_name = dir.file_name()?.to_str()?.to_string();
    let (meta, body) = parse_frontmatter(&text);
    let name = meta.get("name").cloned().unwrap_or_else(|| dir_name.clone());
    if validate_name(&name).is_err() {
        tracing::warn!(dir = %dir.display(), "스킬 이름이 올바르지 않아 건너뜀");
        return None;
    }
    let description = meta
        .get("description")
        .cloned()
        .filter(|d| !d.is_empty())
        .or_else(|| body.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).map(String::from))
        .unwrap_or_default();
    Some(Skill { name, description, dir: dir.to_path_buf(), scope })
}

/// `---` 로 감싼 앞머리의 `키: 값` 줄을 읽는다 (YAML 의 한 줄 문자열만 지원, 따옴표는 벗긴다).
/// 앞머리가 없으면 빈 맵과 전체 본문.
pub fn parse_frontmatter(text: &str) -> (BTreeMap<String, String>, &str) {
    let mut meta = BTreeMap::new();
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = t.strip_prefix("---").and_then(|r| r.strip_prefix('\n').or_else(|| r.strip_prefix("\r\n"))) else {
        return (meta, t);
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let l = line.trim_end();
        if l == "---" {
            return (meta, &rest[offset..]);
        }
        if l.starts_with(' ') || l.starts_with('\t') || l.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = l.split_once(':') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                .unwrap_or(v);
            meta.insert(k.trim().to_string(), v.to_string());
        }
    }
    // 닫는 줄이 없으면 앞머리로 보지 않는다.
    (BTreeMap::new(), t)
}

pub fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' || c == '.');
    if ok {
        Ok(())
    } else {
        Err(format!("스킬 이름 `{name}` 은 소문자·숫자·`-`·`_`·`.` 로 된 {MAX_NAME}자 이하여야 합니다"))
    }
}

/// 새로 쓰는 SKILL.md 가 올바른지 본다: 앞머리의 name 이 디렉터리 이름과 같고 description 이 있어야 한다.
fn validate_skill_md(name: &str, content: &str) -> Result<(), String> {
    if content.len() > MAX_SKILL_BYTES {
        return Err(format!("SKILL.md 가 너무 깁니다 ({}바이트, 최대 {MAX_SKILL_BYTES})", content.len()));
    }
    let (meta, body) = parse_frontmatter(content);
    if meta.is_empty() {
        return Err("SKILL.md 는 `---` 로 감싼 앞머리(name, description)로 시작해야 합니다".into());
    }
    match meta.get("name") {
        Some(n) if n == name => {}
        Some(n) => return Err(format!("앞머리 name `{n}` 이 스킬 이름 `{name}` 과 다릅니다")),
        None => return Err("앞머리에 name 이 없습니다".into()),
    }
    match meta.get("description") {
        Some(d) if !d.is_empty() && d.chars().count() <= MAX_DESCRIPTION => {}
        Some(d) if !d.is_empty() => return Err(format!("description 은 {MAX_DESCRIPTION}자 이하여야 합니다")),
        _ => return Err("앞머리에 description 이 없습니다 (언제 이 스킬을 쓰는지 한 줄로)".into()),
    }
    if body.trim().is_empty() {
        return Err("SKILL.md 본문(지침)이 비어 있습니다".into());
    }
    Ok(())
}

/// 비밀값처럼 보이는 내용은 스킬에 쓰지 않는다 (스킬은 매 세션 프롬프트에 노출된다).
fn looks_secret(s: &str) -> bool {
    const MARKERS: &[&str] = &["-----BEGIN", "sk-ant-", "sk-proj-", "ghp_", "github_pat_", "AKIA", "xoxb-", "xoxp-"];
    MARKERS.iter().any(|m| s.contains(m))
}

/// 시스템 프롬프트용 스킬 목록. 스킬이 없으면 None.
pub fn index_prompt(skills: &[Skill], max_description_chars: usize) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut out = String::from(
        "Skills are task playbooks. When a request matches a skill's description, call skill_view with its \
         name before starting and follow its instructions.\n",
    );
    for s in skills {
        let d = truncate_chars(&s.description.replace('\n', " "), max_description_chars);
        out.push_str(&format!("- {}: {d}\n", s.name));
    }
    Some(out.trim_end().to_string())
}

/// 사용자가 `/<스킬>` 로 직접 부를 때 모델에게 보낼 메시지.
pub fn invocation_message(skill: &Skill, request: &str) -> std::io::Result<String> {
    let body = std::fs::read_to_string(skill.skill_md())?;
    let request = request.trim();
    let request =
        if request.is_empty() { "(추가 요청 없음: 스킬의 기본 절차를 따른다)" } else { request };
    Ok(format!(
        "사용자가 `{name}` 스킬을 실행했습니다. 아래 지침을 따라 요청을 처리하세요. 참고 파일은 skill_view 의 file 로 읽습니다.\n\n\
         <skill name=\"{name}\" dir=\"{dir}\">\n{body}\n</skill>\n\n요청: {request}",
        name = skill.name,
        dir = skill.dir.display(),
        body = body.trim(),
    ))
}

/// 스킬 디렉터리 안의 상대 경로만 허용한다 (`..`, 절대 경로, 심볼릭 링크로 밖에 나가기 금지).
fn resolve_inside(dir: &Path, rel: &str) -> Result<PathBuf, ToolError> {
    let p = Path::new(rel);
    if rel.is_empty() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(ToolError(format!("`{rel}`: 스킬 디렉터리 안의 상대 경로만 쓸 수 있습니다")));
    }
    let full = dir.join(p);
    if let (Ok(base), Ok(real)) = (dir.canonicalize(), full.canonicalize())
        && !real.starts_with(&base)
    {
        return Err(ToolError(format!("`{rel}` 는 스킬 디렉터리 밖을 가리킵니다")));
    }
    Ok(full)
}

/// 스킬 디렉터리의 파일 목록 (SKILL.md 제외, 상대 경로).
fn list_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for entry in ignore::WalkBuilder::new(dir).hidden(true).follow_links(false).build().flatten() {
        if out.len() >= MAX_LISTED_FILES {
            out.push("…".into());
            break;
        }
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        if let Ok(rel) = p.strip_prefix(dir) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel != SKILL_FILE {
                out.push(rel);
            }
        }
    }
    out.sort();
    out
}

fn skills_cfg(cx: &ToolContext) -> &SkillsConfig {
    &cx.settings.skills
}

pub struct SkillView;

#[derive(Deserialize)]
struct ViewArgs {
    name: Option<String>,
    #[serde(default)]
    file: Option<String>,
}

#[async_trait]
impl Tool for SkillView {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill_view".into(),
            description: "스킬을 읽는다. name 을 주면 그 스킬의 SKILL.md 와 참고 파일 목록을, name 과 file 을 주면 \
                스킬 디렉터리 안의 그 파일을 돌려준다. name 없이 부르면 모든 스킬 목록. 시스템 프롬프트의 스킬 목록 중 \
                요청에 맞는 것이 있으면 일을 시작하기 전에 읽고 따른다."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "스킬 이름"},
                    "file": {"type": "string", "description": "스킬 디렉터리 기준 상대 경로 (예: references/api.md)"}
                }
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "skills"
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: ViewArgs = serde_json::from_value(args)?;
        let cwd = cx.cwd();
        let Some(name) = a.name.filter(|n| !n.is_empty()) else {
            let all = discover(&cx.home, &cwd, skills_cfg(cx));
            if all.is_empty() {
                return Ok(format!("스킬이 없습니다. 사용자 스킬 디렉터리: {}", cx.home.skills_dir().display()));
            }
            return Ok(all
                .iter()
                .map(|s| format!("- {} ({}): {}", s.name, s.scope.label(), s.description))
                .collect::<Vec<_>>()
                .join("\n"));
        };
        let skill = find(&cx.home, &cwd, skills_cfg(cx), &name)
            .ok_or_else(|| ToolError(format!("스킬 `{name}` 이 없습니다. name 없이 부르면 목록을 봅니다")))?;
        if let Some(file) = a.file.filter(|f| !f.is_empty()) {
            let path = resolve_inside(&skill.dir, &file)?;
            let bytes = std::fs::read(&path).map_err(|e| ToolError(format!("{file}: {e}")))?;
            return String::from_utf8(bytes).map_err(|_| ToolError(format!("{file}: 텍스트 파일이 아닙니다")));
        }
        let body = std::fs::read_to_string(skill.skill_md())?;
        let files = list_files(&skill.dir);
        let mut out =
            format!("<skill name=\"{}\" dir=\"{}\">\n{}\n</skill>", skill.name, skill.dir.display(), body.trim());
        if !files.is_empty() {
            out.push_str(&format!(
                "\n\n이 스킬의 다른 파일 (skill_view 의 file 로 읽기, 스크립트는 dir 기준 경로로 실행):\n{}",
                files.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n")
            ));
        }
        Ok(out)
    }
}

pub struct SkillManage;

#[derive(Deserialize)]
struct ManageArgs {
    action: String,
    name: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    old_text: Option<String>,
    #[serde(default)]
    new_text: Option<String>,
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("kkotge-tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

#[async_trait]
impl Tool for SkillManage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill_manage".into(),
            description: "사용자 스킬(~/.kkotge/skills)을 만들고 고친다. 여러 단계로 된 작업을 해냈고 다시 쓸 만한 절차라면 \
                스킬로 남긴다. SKILL.md 는 '---\\nname: <이름>\\ndescription: <언제 쓰는지 한 줄>\\n---' 앞머리 뒤에 \
                단계별 지침을 쓴다. 비밀값은 넣지 않는다. 새 스킬은 다음 세션의 스킬 목록에 나타나지만 skill_view 로는 바로 읽힌다.\n\
                action: create(content=SKILL.md 전체), edit(content 로 SKILL.md 교체), patch(old_text→new_text, file 을 주면 그 파일), \
                write_file(file, content), remove_file(file), delete(스킬 전체 삭제)"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "edit", "patch", "write_file", "remove_file", "delete"]},
                    "name": {"type": "string", "description": "스킬 이름 (소문자·숫자·-·_·.)"},
                    "content": {"type": "string"},
                    "file": {"type": "string", "description": "스킬 디렉터리 기준 상대 경로 (SKILL.md 가 아닌 파일)"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"}
                },
                "required": ["action", "name"]
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "skills"
    }
    fn summarize(&self, args: &Value) -> String {
        let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
        let file = s("file");
        if file.is_empty() {
            format!("{} {}", s("action"), s("name"))
        } else {
            format!("{} {}/{file}", s("action"), s("name"))
        }
    }
    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: ManageArgs = serde_json::from_value(args)?;
        validate_name(&a.name).map_err(ToolError)?;
        let dir = cx.home.skills_dir().join(&a.name);
        let md = dir.join(SKILL_FILE);
        let exists = md.is_file();
        let need = |v: Option<String>, what: &str| {
            v.ok_or_else(|| ToolError(format!("{} 에는 {what} 가 필요합니다", a.action)))
        };
        let check_secret = |c: &str| {
            if looks_secret(c) {
                Err(ToolError("비밀값(키·토큰)처럼 보이는 내용은 스킬에 저장하지 않습니다".into()))
            } else {
                Ok(())
            }
        };
        match a.action.as_str() {
            "create" | "edit" => {
                let content = need(a.content, "content")?;
                if a.action == "create" && exists {
                    return Err(ToolError(format!("스킬 `{}` 이 이미 있습니다. edit 나 patch 를 쓰세요", a.name)));
                }
                if a.action == "edit" && !exists {
                    return Err(ToolError(format!("사용자 스킬 `{}` 이 없습니다. create 를 쓰세요", a.name)));
                }
                validate_skill_md(&a.name, &content).map_err(ToolError)?;
                check_secret(&content)?;
                write_atomic(&md, &content)?;
                Ok(format!(
                    "스킬 `{}` 을 {} ({})",
                    a.name,
                    if a.action == "create" { "만들었습니다" } else { "고쳤습니다" },
                    md.display()
                ))
            }
            "patch" => {
                if !exists {
                    return Err(ToolError(format!("사용자 스킬 `{}` 이 없습니다", a.name)));
                }
                let old = need(a.old_text, "old_text")?;
                let new = need(a.new_text, "new_text")?;
                let target = match a.file.as_deref().filter(|f| !f.is_empty()) {
                    Some(f) => resolve_inside(&dir, f)?,
                    None => md.clone(),
                };
                let text = std::fs::read_to_string(&target)?;
                match text.matches(old.as_str()).count() {
                    0 => return Err(ToolError("old_text 를 찾지 못했습니다".into())),
                    1 => {}
                    n => return Err(ToolError(format!("old_text 가 {n}번 나옵니다. 더 길게 잡아 하나만 맞게 하세요"))),
                }
                let updated = text.replacen(old.as_str(), &new, 1);
                if target == md {
                    validate_skill_md(&a.name, &updated).map_err(ToolError)?;
                }
                check_secret(&new)?;
                write_atomic(&target, &updated)?;
                Ok(format!("`{}` 을 고쳤습니다", target.display()))
            }
            "write_file" => {
                if !exists {
                    return Err(ToolError(format!("먼저 스킬 `{}` 을 create 하세요", a.name)));
                }
                let file = need(a.file, "file")?;
                let content = need(a.content, "content")?;
                let target = resolve_inside(&dir, &file)?;
                if target == md {
                    return Err(ToolError("SKILL.md 는 edit 나 patch 로 고치세요".into()));
                }
                if content.len() > MAX_SKILL_BYTES {
                    return Err(ToolError(format!("파일이 너무 깁니다 (최대 {MAX_SKILL_BYTES}바이트)")));
                }
                check_secret(&content)?;
                write_atomic(&target, &content)?;
                Ok(format!("`{}` 을 썼습니다", target.display()))
            }
            "remove_file" => {
                let file = need(a.file, "file")?;
                let target = resolve_inside(&dir, &file)?;
                if target == md {
                    return Err(ToolError("SKILL.md 는 지울 수 없습니다. 스킬 전체는 delete 로 지웁니다".into()));
                }
                std::fs::remove_file(&target).map_err(|e| ToolError(format!("{file}: {e}")))?;
                Ok(format!("`{}` 을 지웠습니다", target.display()))
            }
            "delete" => {
                if !exists {
                    return Err(ToolError(format!(
                        "사용자 스킬 `{}` 이 없습니다 (프로젝트·추가 디렉터리 스킬은 지우지 않습니다)",
                        a.name
                    )));
                }
                std::fs::remove_dir_all(&dir)?;
                Ok(format!("스킬 `{}` 을 지웠습니다", a.name))
            }
            other => Err(ToolError(format!("알 수 없는 action `{other}`"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;

    const MD: &str = "---\nname: deploy\ndescription: \"서비스 배포 절차\"\n---\n# 배포\n1. 테스트\n2. 태그\n";

    #[test]
    fn frontmatter_parsing() {
        let (m, body) = parse_frontmatter(MD);
        assert_eq!(m["name"], "deploy");
        assert_eq!(m["description"], "서비스 배포 절차");
        assert!(body.starts_with("# 배포"));
        let (m, body) = parse_frontmatter("# 제목\n본문");
        assert!(m.is_empty() && body.starts_with("# 제목"));
        // 닫히지 않은 앞머리는 본문으로 본다.
        assert!(parse_frontmatter("---\nname: x\n본문").0.is_empty());
    }

    #[test]
    fn names() {
        assert!(validate_name("data-eda_v2.1").is_ok());
        for bad in ["", "Deploy", "-x", "a/b", "../x", "공백 있음"] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn discovery_precedence_and_index() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().join("home"));
        let cwd = dir.path().join("proj");
        let write = |root: &Path, name: &str, desc: &str| {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(
                root.join(name).join(SKILL_FILE),
                format!("---\nname: {name}\ndescription: {desc}\n---\n본문"),
            )
            .unwrap();
        };
        write(&home.skills_dir(), "deploy", "사용자 배포");
        write(&home.skills_dir(), "eda", "데이터 탐색");
        write(&cwd.join(".kkotge/skills"), "deploy", "프로젝트 배포");
        std::fs::create_dir_all(home.skills_dir().join("empty")).unwrap();

        let cfg = SkillsConfig::default();
        let all = discover(&home, &cwd, &cfg);
        assert_eq!(all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["deploy", "eda"]);
        assert_eq!(all[0].description, "프로젝트 배포");
        assert_eq!(all[0].scope, Scope::Project);

        let no_project = SkillsConfig { load_project: false, ..Default::default() };
        assert_eq!(discover(&home, &cwd, &no_project)[0].description, "사용자 배포");

        let idx = index_prompt(&all, 4).unwrap();
        assert!(idx.contains("- deploy: 프로젝트…"));
        assert!(index_prompt(&[], 10).is_none());
    }

    #[tokio::test]
    async fn manage_then_view() {
        let dir = tempfile::tempdir().unwrap();
        let cx = testutil::context(dir.path());
        let call = |tool: &'static dyn Tool, v: Value| {
            let cx = cx.clone();
            async move { tool.call(v, &cx).await }
        };
        // 앞머리 이름이 다르면 거부
        let bad = MD.replace("name: deploy", "name: other");
        assert!(call(&SkillManage, json!({"action":"create","name":"deploy","content":bad})).await.is_err());
        call(&SkillManage, json!({"action":"create","name":"deploy","content":MD})).await.unwrap();
        assert!(call(&SkillManage, json!({"action":"create","name":"deploy","content":MD})).await.is_err());
        call(
            &SkillManage,
            json!({"action":"write_file","name":"deploy","file":"references/checklist.md","content":"- 롤백 확인"}),
        )
        .await
        .unwrap();
        for evil in ["../x.md", "/etc/passwd", "a/../../x"] {
            let r = call(&SkillManage, json!({"action":"write_file","name":"deploy","file":evil,"content":"x"})).await;
            assert!(r.is_err(), "{evil}");
        }
        assert!(
            call(&SkillManage, json!({"action":"write_file","name":"deploy","file":"k.txt","content":"sk-ant-xxx"}))
                .await
                .is_err()
        );
        call(&SkillManage, json!({"action":"patch","name":"deploy","old_text":"2. 태그","new_text":"2. 태그 푸시"}))
            .await
            .unwrap();

        let view = call(&SkillView, json!({"name":"deploy"})).await.unwrap();
        assert!(view.contains("2. 태그 푸시"));
        assert!(view.contains("- references/checklist.md"));
        let file = call(&SkillView, json!({"name":"deploy","file":"references/checklist.md"})).await.unwrap();
        assert_eq!(file, "- 롤백 확인");
        assert!(call(&SkillView, json!({"name":"deploy","file":"../../.home"})).await.is_err());
        assert!(call(&SkillView, json!({})).await.unwrap().contains("deploy (사용자): 서비스 배포 절차"));

        call(&SkillManage, json!({"action":"delete","name":"deploy"})).await.unwrap();
        assert!(call(&SkillView, json!({"name":"deploy"})).await.is_err());
    }
}
