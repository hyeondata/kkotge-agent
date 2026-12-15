//! terminal 도구: bash 명령 실행.
//!
//! 명령마다 새 `bash -c` 를 띄우고, 끝날 때의 `$PWD` 를 표식으로 받아 다음 명령의 작업 디렉터리로
//! 쓴다 (`cd` 가 다음 호출에도 유지된다). 시간 초과나 취소 시 프로세스 그룹 전체를 종료한다.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use kkotge_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{Tool, ToolContext, ToolError, ToolResult, head_tail};

const CWD_MARKER: &str = "__KKOTGE_CWD__";
const MAX_OUTPUT_CHARS: usize = 50_000;
/// 메모리에 들고 있을 출력의 앞/뒤 크기.
const KEEP_BYTES: usize = 512 * 1024;

/// 자식 프로세스(터미널 명령, MCP 서버)에 넘기지 않는 비밀 환경변수.
pub const SCRUBBED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "TAVILY_API_KEY",
    "BRAVE_SEARCH_API_KEY",
    "TELEGRAM_BOT_TOKEN",
    "SLACK_BOT_TOKEN",
    "SLACK_APP_TOKEN",
];

pub struct Terminal;

#[derive(Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    workdir: Option<String>,
}

#[async_trait]
impl Tool for Terminal {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "terminal".into(),
            description: "bash 명령을 실행하고 stdout+stderr 와 종료 코드를 돌려준다. `cd` 는 다음 호출에도 유지된다. \
                대화형 명령(vim, less, 비밀번호 입력)은 쓰지 않는다. 오래 도는 서버는 \
                `nohup cmd > out.log 2>&1 &` 처럼 출력을 파일로 돌려 백그라운드로 띄운다. \
                파일 읽기/쓰기/검색은 전용 도구(read_file, write_file, patch, search_files)를 우선 쓴다."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": "integer", "description": "기본 180초, 최대 3600초"},
                    "workdir": {"type": "string", "description": "이 명령만 실행할 디렉터리"}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }
    fn toolset(&self) -> &'static str {
        "terminal"
    }
    fn summarize(&self, args: &Value) -> String {
        crate::truncate_chars(args["command"].as_str().unwrap_or("?").lines().next().unwrap_or(""), 160)
    }

    async fn call(&self, args: Value, cx: &ToolContext) -> ToolResult {
        let a: Args = serde_json::from_value(args).map_err(|e| format!("인자 오류: {e}"))?;
        if a.command.trim().is_empty() {
            return Err(ToolError("command 가 비어 있습니다".into()));
        }
        cx.gate.check_command("terminal", &a.command).await.map_err(ToolError)?;

        let dir = match &a.workdir {
            Some(w) => cx.resolve(w),
            None => cx.cwd(),
        };
        if !dir.is_dir() {
            return Err(ToolError(format!("작업 디렉터리가 없습니다: {}", dir.display())));
        }
        let timeout = Duration::from_secs(a.timeout_secs.unwrap_or(cx.settings.terminal_timeout_secs).clamp(1, 3600));
        let script = format!(
            "{{\n{}\n}} 2>&1\n__kkotge_ec=$?\nprintf '\\n{CWD_MARKER}%s\\n' \"$PWD\"\nexit $__kkotge_ec",
            a.command
        );
        let mut cmd = tokio::process::Command::new("bash");
        cmd.arg("-c")
            .arg(script)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for key in SCRUBBED_ENV {
            cmd.env_remove(key);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| format!("bash 를 실행할 수 없습니다: {e}"))?;
        let pid = child.id();
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        let run = async {
            let (out, err) = tokio::join!(read_capped(stdout), read_capped(stderr));
            let status = child.wait().await;
            (out, err, status)
        };
        let outcome = tokio::select! {
            r = run => Ok(r),
            _ = tokio::time::sleep(timeout) => Err(format!("{}초 시간 초과로 종료했습니다", timeout.as_secs())),
            _ = cx.cancel.cancelled() => Err("사용자가 중단했습니다".to_string()),
        };
        let (out, err, status) = match outcome {
            Ok(r) => r,
            Err(reason) => {
                kill_group(pid);
                return Err(ToolError(reason));
            }
        };

        let mut text = out;
        if !err.trim().is_empty() {
            text.push_str(&err);
        }
        let (body, new_cwd) = split_marker(&text);
        if a.workdir.is_none()
            && let Some(d) = new_cwd.map(std::path::PathBuf::from).filter(|d| d.is_dir())
        {
            cx.set_cwd(d);
        }
        let code = status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
        let body = head_tail(body.trim_end(), MAX_OUTPUT_CHARS, "");
        Ok(if body.is_empty() {
            format!("exit code: {code}\n(출력 없음)")
        } else {
            format!("exit code: {code}\n{body}")
        })
    }
}

/// 출력이 아주 커도 메모리를 다 쓰지 않게 앞/뒤 일부만 남긴다.
async fn read_capped(mut r: impl AsyncRead + Unpin) -> String {
    let mut head: Vec<u8> = Vec::new();
    let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut dropped = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if head.len() < KEEP_BYTES {
                head.push(b);
            } else {
                tail.push_back(b);
                if tail.len() > KEEP_BYTES {
                    tail.pop_front();
                    dropped += 1;
                }
            }
        }
    }
    let mut s = String::from_utf8_lossy(&head).into_owned();
    if dropped > 0 {
        s.push_str(&format!("\n… [{dropped} bytes 생략] …\n"));
    }
    let tail: Vec<u8> = tail.into_iter().collect();
    s.push_str(&String::from_utf8_lossy(&tail));
    s
}

fn split_marker(text: &str) -> (&str, Option<&str>) {
    match text.rfind(CWD_MARKER) {
        Some(idx) => {
            let cwd = text[idx + CWD_MARKER.len()..].lines().next().map(str::trim).filter(|s| !s.is_empty());
            (text[..idx].trim_end_matches('\n'), cwd)
        }
        None => (text, None),
    }
}

fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::context;

    #[tokio::test]
    async fn runs_and_tracks_cwd() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let cx = context(dir.path());
        let out = Terminal.call(json!({"command": "echo hi; echo err >&2; cd sub"}), &cx).await.unwrap();
        assert!(out.starts_with("exit code: 0\nhi\nerr"), "{out}");
        assert!(!out.contains(CWD_MARKER));
        assert_eq!(cx.cwd(), dir.path().join("sub").canonicalize().unwrap());
        let out = Terminal.call(json!({"command": "basename \"$PWD\"; exit 3"}), &cx).await.unwrap();
        assert_eq!(out, "exit code: 3\nsub");
    }

    #[tokio::test]
    async fn timeout_kills_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let started = std::time::Instant::now();
        let err = Terminal.call(json!({"command": "sleep 30 & sleep 30", "timeout_secs": 1}), &cx).await.unwrap_err();
        assert!(err.0.contains("시간 초과"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn blocked_commands_never_run() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let err = Terminal.call(json!({"command": "rm -rf /"}), &cx).await.unwrap_err();
        assert!(err.0.contains("차단"));
    }

    #[tokio::test]
    async fn api_keys_are_not_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let cx = context(dir.path());
        let out = Terminal.call(json!({"command": "echo \"[${ANTHROPIC_API_KEY:-unset}]\""}), &cx).await.unwrap();
        assert!(out.ends_with("[unset]"), "{out}");
    }
}
