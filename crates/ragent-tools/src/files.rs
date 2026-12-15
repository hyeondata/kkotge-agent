//! 파일 도구: read_file, write_file, patch, search_files.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ragent_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::approval::path_risk;
use crate::{Tool, ToolContext, ToolError, ToolResult, display_path, truncate_chars};

const MAX_READ_BYTES: u64 = 20 * 1024 * 1024;
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;

fn spec(name: &str, description: &str, parameters: Value) -> ToolSpec {
    ToolSpec { name: name.into(), description: description.into(), parameters }
}

fn parse<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args).map_err(|e| ToolError(format!("인자 오류: {e}")))
}

async fn guard_path(cx: &ToolContext, tool: &str, path: &Path, writing: bool) -> Result<(), ToolError> {
    if let Some(reason) = path_risk(path, &cx.cwd(), writing) {
        cx.gate.require(tool, &path.display().to_string(), &reason).await.map_err(ToolError)?;
    }
    Ok(())
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0)
}

// ---------------------------------------------------------------- read_file

pub struct ReadFile;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        spec(
            "read_file",
            "텍스트 파일을 줄 번호와 함께 읽는다. 큰 파일은 offset(1부터)과 limit 으로 나눠 읽는다. \
             파일을 고치기 전에 먼저 읽어서 정확한 내용을 확인한다.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "파일 경로 (작업 디렉터리 기준 상대 경로 가능)"},
                    "offset": {"type": "integer", "description": "읽기 시작할 줄 번호 (1부터)"},
                    "limit": {"type": "integer", "description": "읽을 최대 줄 수 (기본 2000)"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        )
    }
    fn toolset(&self) -> &'static str {
        "files"
    }
    fn read_only(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        args["path"].as_str().unwrap_or("?").to_string()
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: ReadArgs = parse(args)?;
        let path = cx.resolve(&a.path);
        guard_path(cx, "read_file", &path, false).await?;
        let meta = tokio::fs::metadata(&path).await.map_err(|e| format!("{}: {e}", a.path))?;
        if meta.is_dir() {
            return Err(ToolError(format!("{} 는 디렉터리입니다. search_files 나 terminal 의 ls 를 쓰세요", a.path)));
        }
        if meta.len() > MAX_READ_BYTES {
            return Err(ToolError(format!(
                "파일이 너무 큽니다 ({} bytes). terminal 에서 head/tail/grep 으로 필요한 부분만 보세요",
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&path).await.map_err(|e| format!("{}: {e}", a.path))?;
        if is_binary(&bytes) {
            return Ok(format!("(바이너리 파일, {} bytes)", bytes.len()));
        }
        let text = String::from_utf8_lossy(&bytes);
        let total = text.lines().count();
        if total == 0 {
            return Ok("(빈 파일)".into());
        }
        let start = a.offset.unwrap_or(1).max(1);
        let limit = a.limit.unwrap_or(DEFAULT_READ_LINES).max(1);
        if start > total {
            return Err(ToolError(format!("offset {start} 이 파일 길이({total}줄)를 넘습니다")));
        }
        let mut out = String::new();
        for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
            let _ = writeln!(out, "{:>6}\t{}", i + 1, truncate_chars(line, MAX_LINE_CHARS));
        }
        let end = (start - 1 + limit).min(total);
        if end < total {
            let _ = write!(out, "\n({}줄 중 {start}-{end}줄. 이어 읽으려면 offset={})", total, end + 1);
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- write_file

pub struct WriteFile;

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

/// 같은 디렉터리의 임시 파일에 쓴 뒤 이름을 바꿔 원자적으로 쓴다.
async fn atomic_write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.ragent-tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    tokio::fs::write(&tmp, content).await?;
    if let Ok(meta) = tokio::fs::metadata(path).await {
        let _ = tokio::fs::set_permissions(&tmp, meta.permissions()).await;
    }
    match tokio::fs::rename(&tmp, path).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(e)
        }
    }
}

#[async_trait]
impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        spec(
            "write_file",
            "파일 전체를 새 내용으로 쓴다 (없으면 만들고, 상위 디렉터리도 만든다). \
             기존 파일의 일부만 고칠 때는 patch 를 쓴다.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string", "description": "파일 전체 내용"}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        )
    }
    fn toolset(&self) -> &'static str {
        "files"
    }
    fn summarize(&self, args: &Value) -> String {
        let lines = args["content"].as_str().map(|c| c.lines().count()).unwrap_or(0);
        format!("{} ({lines}줄)", args["path"].as_str().unwrap_or("?"))
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: WriteArgs = parse(args)?;
        let path = cx.resolve(&a.path);
        guard_path(cx, "write_file", &path, true).await?;
        let existed = tokio::fs::try_exists(&path).await.unwrap_or(false);
        atomic_write(&path, a.content.as_bytes()).await.map_err(|e| format!("{}: {e}", a.path))?;
        Ok(format!(
            "{} {} ({} bytes, {}줄)",
            if existed { "덮어씀:" } else { "만듦:" },
            display_path(&path, &cx.cwd()),
            a.content.len(),
            a.content.lines().count()
        ))
    }
}

// ---------------------------------------------------------------- patch

pub struct Patch;

#[derive(Deserialize)]
struct PatchArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

/// `old` 를 `new` 로 바꾼다. 정확히 한 번 나와야 하며 (replace_all 제외), 바꾼 위치 주변을 돌려준다.
pub fn apply_patch(text: &str, old: &str, new: &str, replace_all: bool) -> Result<(String, usize), String> {
    if old.is_empty() {
        return Err("old_string 이 비어 있습니다. 새 파일은 write_file 로 만드세요".into());
    }
    if old == new {
        return Err("old_string 과 new_string 이 같습니다".into());
    }
    let count = text.matches(old).count();
    match (count, replace_all) {
        (0, _) => {
            let hint = closest_line_hint(text, old);
            Err(format!(
                "old_string 을 파일에서 찾지 못했습니다. 공백과 들여쓰기까지 정확히 같아야 합니다. \
                 read_file 로 다시 확인하세요.{hint}"
            ))
        }
        (n, false) if n > 1 => Err(format!(
            "old_string 이 {n}번 나옵니다. 주변 줄을 더 넣어 한 곳만 가리키게 하거나 replace_all=true 를 쓰세요"
        )),
        (n, true) => Ok((text.replace(old, new), n)),
        _ => Ok((text.replacen(old, new, 1), 1)),
    }
}

fn closest_line_hint(text: &str, old: &str) -> String {
    let first = old.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if first.is_empty() {
        return String::new();
    }
    match text.lines().position(|l| l.trim() == first) {
        Some(i) => format!(" (첫 줄과 내용이 같은 줄이 {}번째 줄에 있습니다. 들여쓰기나 다음 줄을 확인하세요)", i + 1),
        None => String::new(),
    }
}

fn snippet_around(text: &str, needle: &str, context: usize) -> String {
    let Some(pos) = text.find(needle) else { return String::new() };
    let start_line = text[..pos].lines().count().max(1);
    let changed = needle.lines().count().max(1);
    let from = start_line.saturating_sub(context).max(1);
    let to = start_line + changed + context;
    text.lines()
        .enumerate()
        .filter(|(i, _)| (from..to).contains(&(i + 1)))
        .map(|(i, l)| format!("{:>6}\t{}", i + 1, truncate_chars(l, 300)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl Tool for Patch {
    fn spec(&self) -> ToolSpec {
        spec(
            "patch",
            "파일의 한 부분을 찾아 바꾼다. old_string 은 파일 안에서 정확히 한 번 나와야 한다 \
             (공백·들여쓰기 포함). 여러 곳을 모두 바꾸려면 replace_all=true.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string", "description": "바꿀 원래 텍스트"},
                    "new_string": {"type": "string", "description": "새 텍스트"},
                    "replace_all": {"type": "boolean"}
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        )
    }
    fn toolset(&self) -> &'static str {
        "files"
    }
    fn summarize(&self, args: &Value) -> String {
        args["path"].as_str().unwrap_or("?").to_string()
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: PatchArgs = parse(args)?;
        let path = cx.resolve(&a.path);
        guard_path(cx, "patch", &path, true).await?;
        let text = tokio::fs::read_to_string(&path).await.map_err(|e| format!("{}: {e}", a.path))?;
        let (updated, n) = apply_patch(&text, &a.old_string, &a.new_string, a.replace_all).map_err(ToolError)?;
        atomic_write(&path, updated.as_bytes()).await.map_err(|e| format!("{}: {e}", a.path))?;
        let around = if a.new_string.is_empty() { String::new() } else { snippet_around(&updated, &a.new_string, 3) };
        Ok(format!("{} 수정 ({n}곳)\n{around}", display_path(&path, &cx.cwd())))
    }
}

// ---------------------------------------------------------------- search_files

pub struct SearchFiles;

#[derive(Deserialize)]
struct SearchArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    case_insensitive: bool,
    #[serde(default)]
    max_results: Option<usize>,
}

#[async_trait]
impl Tool for SearchFiles {
    fn spec(&self) -> ToolSpec {
        spec(
            "search_files",
            "파일 내용을 정규식으로 찾거나(mode=content, 기본) 파일 이름을 glob 으로 찾는다(mode=files). \
             .gitignore 를 따르고 숨김 파일과 바이너리는 건너뛴다.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "content: 정규식, files: glob (예: **/*.rs)"},
                    "path": {"type": "string", "description": "찾을 디렉터리 (기본: 작업 디렉터리)"},
                    "glob": {"type": "string", "description": "content 모드에서 대상 파일 glob (예: *.rs)"},
                    "mode": {"type": "string", "enum": ["content", "files"]},
                    "case_insensitive": {"type": "boolean"},
                    "max_results": {"type": "integer", "description": "기본 100"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        )
    }
    fn toolset(&self) -> &'static str {
        "files"
    }
    fn read_only(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        format!("{} in {}", args["pattern"].as_str().unwrap_or("?"), args["path"].as_str().unwrap_or("."))
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: SearchArgs = parse(args)?;
        let root = cx.resolve(a.path.as_deref().unwrap_or("."));
        let cwd = cx.cwd();
        let cancel = cx.cancel.clone();
        let max = a.max_results.unwrap_or(100).clamp(1, 1000);
        let files_mode = a.mode.as_deref() == Some("files");
        tokio::task::spawn_blocking(move || {
            if files_mode {
                find_files(&root, &cwd, &a.pattern, max, &cancel)
            } else {
                grep(&root, &cwd, &a.pattern, a.glob.as_deref(), a.case_insensitive, max, &cancel)
            }
        })
        .await
        .map_err(|e| ToolError(e.to_string()))?
    }
}

fn walker(root: &Path, glob: Option<&str>) -> Result<ignore::Walk, ToolError> {
    let mut b = ignore::WalkBuilder::new(root);
    b.hidden(true).git_ignore(true).git_global(true).parents(true).require_git(false);
    if let Some(g) = glob {
        let mut ov = ignore::overrides::OverrideBuilder::new(root);
        ov.add(g).map_err(|e| format!("glob 오류: {e}"))?;
        b.overrides(ov.build().map_err(|e| format!("glob 오류: {e}"))?);
    }
    Ok(b.build())
}

fn find_files(
    root: &Path,
    cwd: &Path,
    pattern: &str,
    max: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> ToolResult {
    let mut found: Vec<PathBuf> = Vec::new();
    for entry in walker(root, Some(pattern))? {
        if cancel.is_cancelled() {
            return Err(ToolError("취소됨".into()));
        }
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_some_and(|t| t.is_file()) {
            found.push(entry.into_path());
            if found.len() > max {
                break;
            }
        }
    }
    if found.is_empty() {
        return Ok("일치하는 파일이 없습니다".into());
    }
    let more = found.len() > max;
    found.truncate(max);
    let mut out: Vec<String> = found.iter().map(|p| display_path(p, cwd)).collect();
    out.sort();
    if more {
        out.push(format!("(결과가 {max}개를 넘어 잘렸습니다. 범위를 좁히세요)"));
    }
    Ok(out.join("\n"))
}

fn grep(
    root: &Path,
    cwd: &Path,
    pattern: &str,
    glob: Option<&str>,
    case_insensitive: bool,
    max: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> ToolResult {
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .size_limit(10 * 1024 * 1024)
        .build()
        .map_err(|e| format!("정규식 오류: {e}"))?;
    let mut out = Vec::new();
    let mut truncated = false;
    'files: for entry in walker(root, glob)? {
        if cancel.is_cancelled() {
            return Err(ToolError("취소됨".into()));
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if entry.metadata().map(|m| m.len() > 5 * 1024 * 1024).unwrap_or(true) {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else { continue };
        if is_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let shown = display_path(entry.path(), cwd);
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                if out.len() >= max {
                    truncated = true;
                    break 'files;
                }
                out.push(format!("{shown}:{}: {}", i + 1, truncate_chars(line.trim_end(), 300)));
            }
        }
    }
    if out.is_empty() {
        return Ok("일치하는 내용이 없습니다".into());
    }
    if truncated {
        out.push(format!("(결과가 {max}개를 넘어 잘렸습니다. 범위를 좁히세요)"));
    }
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::context;

    #[test]
    fn patch_rules() {
        assert_eq!(apply_patch("a b a", "b", "c", false).unwrap(), ("a c a".into(), 1));
        assert!(apply_patch("a b a", "a", "c", false).unwrap_err().contains("2번"));
        assert_eq!(apply_patch("a b a", "a", "c", true).unwrap(), ("c b c".into(), 2));
        let err = apply_patch("fn x() {\n    y();\n}\n", "fn x() {\n  y();", "z", false).unwrap_err();
        assert!(err.contains("1번째 줄"), "{err}");
        assert!(apply_patch("x", "", "y", false).is_err());
    }

    #[tokio::test]
    async fn read_write_patch_search_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let w = WriteFile.call(json!({"path": "src/lib.rs", "content": "fn a() {}\nfn b() {}\n"}), &cx).await.unwrap();
        assert!(w.contains("만듦"), "{w}");
        let r = ReadFile.call(json!({"path": "src/lib.rs", "offset": 2}), &cx).await.unwrap();
        assert_eq!(r.trim_end(), "     2\tfn b() {}");
        Patch
            .call(json!({"path": "src/lib.rs", "old_string": "fn b() {}", "new_string": "fn b() { a(); }"}), &cx)
            .await
            .unwrap();
        let hits = SearchFiles.call(json!({"pattern": r"a\(\);"}), &cx).await.unwrap();
        assert_eq!(hits, "src/lib.rs:2: fn b() { a(); }");
        let files = SearchFiles.call(json!({"pattern": "**/*.rs", "mode": "files"}), &cx).await.unwrap();
        assert_eq!(files, "src/lib.rs");
    }

    #[tokio::test]
    async fn read_reports_ranges_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let body: String = (1..=10).map(|i| format!("line{i}\n")).collect();
        std::fs::write(dir.path().join("t.txt"), body).unwrap();
        let r = ReadFile.call(json!({"path": "t.txt", "limit": 3}), &cx).await.unwrap();
        assert!(r.contains("offset=4"), "{r}");
        std::fs::write(dir.path().join("b.bin"), [0u8, 1, 2]).unwrap();
        assert!(ReadFile.call(json!({"path": "b.bin"}), &cx).await.unwrap().contains("바이너리"));
        assert!(ReadFile.call(json!({"path": "t.txt", "offset": 99}), &cx).await.is_err());
    }
}
