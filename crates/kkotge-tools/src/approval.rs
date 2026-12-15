//! 위험 명령 탐지와 승인.
//!
//! 판정 순서:
//! 1. 사용자 `deny` 정규식 → 차단
//! 2. 절대 차단 규칙 (루트/홈 통째 삭제, 디스크 포맷, 포크 폭탄 등) → 차단. 어떤 모드에서도 실행하지 않는다.
//! 3. 사용자 `allow` 정규식 → 허용
//! 4. 위험 규칙 → 승인 필요. `manual` 은 묻고, `auto` 는 허용, `deny` 는 거부한다.
//!
//! 정규식 탐지는 보안 경계가 아니다. 셸 문법은 우회 방법이 많으므로 이 게이트는 실수를 막는
//! 안전망으로만 쓰고, 신뢰할 수 없는 입력을 다룰 때는 컨테이너 같은 격리 환경에서 실행한다.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use async_trait::async_trait;
use kkotge_config::{ApprovalMode, ApprovalsConfig};
use regex::{Regex, RegexBuilder};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub tool: String,
    /// 사용자에게 보여 줄 대상 (명령, 경로 등).
    pub detail: String,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// 이번 한 번만 허용.
    Once,
    /// 이 세션 동안 같은 종류(같은 이유)는 다시 묻지 않음.
    Session,
    Deny,
}

/// 사용자에게 묻는 쪽 (CLI 프롬프트 등).
#[async_trait]
pub trait Approver: Send + Sync {
    async fn ask(&self, req: &ApprovalRequest) -> Decision;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Safe,
    NeedsApproval(String),
    Blocked(String),
}

struct Rule {
    re: Regex,
    reason: &'static str,
}

fn rules<P: AsRef<str>>(src: &[(P, &'static str)]) -> Vec<Rule> {
    src.iter()
        .map(|(p, reason)| Rule {
            re: RegexBuilder::new(p.as_ref()).case_insensitive(true).build().expect("내장 정규식"),
            reason,
        })
        .collect()
}

const RM_RECURSIVE: &str = r"\brm\s+(?:-[a-zA-Z-]+\s+)*(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)\s+(?:-[a-zA-Z-]+\s+)*";

fn hardline() -> &'static [Rule] {
    static R: OnceLock<Vec<Rule>> = OnceLock::new();
    R.get_or_init(|| {
        let rm_root = format!(r#"{RM_RECURSIVE}(?:/|/\*|~/?|\$HOME/?|\$\{{HOME\}}/?)(?:[\s;&|]|$)"#);
        rules(&[
            (r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:".to_string(), "포크 폭탄"),
            (r"\bmkfs(?:\.\w+)?\b".to_string(), "파일시스템 포맷"),
            (r"\bdd\b[^|;&]*\bof=/dev/(?:sd|nvme|hd|vd|xvd|disk|mmcblk)".to_string(), "디스크 장치에 직접 쓰기"),
            (r">\s*/dev/(?:sd|nvme|hd|vd|xvd|disk|mmcblk)\w*".to_string(), "디스크 장치 덮어쓰기"),
            (r"\bchmod\s+(?:-\S+\s+)*-[a-zA-Z]*R[a-zA-Z]*\s+\S+\s+/(?:\s|$)".to_string(), "루트 전체 권한 변경"),
            (rm_root, "루트 또는 홈 디렉터리 전체 삭제"),
        ])
    })
}

fn dangerous() -> &'static [Rule] {
    static R: OnceLock<Vec<Rule>> = OnceLock::new();
    R.get_or_init(|| {
        rules(&[
            (r"\brm\s+(?:\S+\s+)*-[a-zA-Z]*[rRfF]", "재귀/강제 삭제 (rm -r/-f)"),
            (r"\brm\s+(?:\S+\s+)*--(?:recursive|force)\b", "재귀/강제 삭제 (rm -r/-f)"),
            (r"\bsudo\b|\bdoas\b", "관리자 권한 실행"),
            (r"\b(?:curl|wget)\b[^|;]*\|\s*(?:sudo\s+)?(?:ba|z|da|k)?sh\b", "원격 스크립트를 바로 실행"),
            (r"\bgit\s+push\b[^;&|]*(?:--force\b|--force-with-lease\b|\s-f\b)", "git 강제 푸시"),
            (r"\bgit\s+reset\s+(?:\S+\s+)*--hard\b", "git reset --hard (작업 내용 삭제)"),
            (r"\bgit\s+clean\s+(?:\S+\s+)*-[a-zA-Z]*f", "git clean (추적 안 된 파일 삭제)"),
            (r"\bgit\s+(?:checkout|restore)\s+(?:--\s+)?\.(?:\s|$)", "작업 트리 변경 사항 폐기"),
            (r"\bgit\s+branch\s+(?:\S+\s+)*-D\b", "git 브랜치 강제 삭제"),
            (r"(?:^|[;&|(]\s*|\bsudo\s+)(?:shutdown|reboot|halt|poweroff)(?:\s|;|&|\||$)", "시스템 종료/재시작"),
            (r"\bkill(?:all)?\s+(?:-\S+\s+)*-1\b|\bpkill\b|\bkillall\b", "여러 프로세스 종료"),
            (r"\bchmod\s+(?:-\S+\s+)*0?777\b", "모든 사용자에게 쓰기 권한"),
            (r"\bchown\s+(?:\S+\s+)*-[a-zA-Z]*R", "재귀 소유자 변경"),
            (r"\b(?:drop|truncate)\s+(?:table|database|schema)\b", "DB 테이블/스키마 삭제"),
            (r"\bdelete\s+from\s+[\w.]+\s*(?:;|$)", "조건 없는 DELETE"),
            (r"\bfind\b.*(?:\s-delete\b|-exec\s+rm\b)", "find 로 일괄 삭제"),
            (r"\bxargs\b.*\brm\b", "xargs 로 일괄 삭제"),
            (r"\bsystemctl\s+(?:stop|disable|mask|restart|kill)\b", "시스템 서비스 제어"),
            (r"\bcrontab\s+-r\b", "crontab 전체 삭제"),
            (r"(?:^|[^>])>\s*(?:~/|\$HOME/)\.(?:bashrc|zshrc|profile|bash_profile|ssh/)", "셸 설정/SSH 파일 덮어쓰기"),
            (r"\bdocker\s+(?:system\s+prune|volume\s+(?:rm|prune)|rm\s+-f)", "Docker 리소스 삭제"),
            (r"\bkubectl\s+delete\b", "Kubernetes 리소스 삭제"),
            (r"\bterraform\s+(?:destroy|apply)\b", "인프라 변경 (terraform)"),
            (r"\b(?:npm|cargo|twine|gem)\s+publish\b|\bpoetry\s+publish\b", "패키지 배포"),
            (r"\b(?:mv|cp)\s+(?:\S+\s+)*\S+\s+/(?:etc|usr|bin|sbin|boot|lib)\b", "시스템 디렉터리 변경"),
        ])
    })
}

/// 읽기/쓰기에 승인이 필요한 경로인지 본다.
pub fn path_risk(path: &Path, cwd: &Path, writing: bool) -> Option<String> {
    let p = path.to_string_lossy();
    let home = std::env::var("HOME").unwrap_or_default();
    let in_home = |sub: &str| !home.is_empty() && p.starts_with(&format!("{home}/{sub}"));
    let credential = in_home(".ssh/")
        || in_home(".aws/")
        || in_home(".gnupg/")
        || in_home(".config/gcloud/")
        || in_home(".kube/")
        || in_home(".kkotge/.env")
        || p.ends_with("/.netrc");
    if credential {
        return Some("자격 증명 파일 접근".into());
    }
    if !writing {
        return None;
    }
    let system = ["/etc/", "/usr/", "/bin/", "/sbin/", "/boot/", "/lib/", "/var/", "/System/"];
    if system.iter().any(|s| p.starts_with(s)) {
        return Some("시스템 경로 수정".into());
    }
    if in_home(".bashrc") || in_home(".zshrc") || in_home(".profile") || in_home(".bash_profile") {
        return Some("셸 설정 파일 수정".into());
    }
    if !path.starts_with(cwd) {
        return Some("작업 디렉터리 밖의 파일 수정".into());
    }
    None
}

pub struct ApprovalGate {
    mode: Mutex<ApprovalMode>,
    allow: Vec<Regex>,
    deny: Vec<Regex>,
    session_ok: Mutex<HashSet<String>>,
    approver: std::sync::Arc<dyn Approver>,
}

impl ApprovalGate {
    pub fn new(cfg: &ApprovalsConfig, approver: std::sync::Arc<dyn Approver>) -> Result<Self, regex::Error> {
        let compile = |v: &[String]| -> Result<Vec<Regex>, regex::Error> {
            v.iter().map(|p| RegexBuilder::new(p).case_insensitive(true).build()).collect()
        };
        Ok(Self {
            mode: Mutex::new(cfg.mode),
            allow: compile(&cfg.allow)?,
            deny: compile(&cfg.deny)?,
            session_ok: Mutex::new(HashSet::new()),
            approver,
        })
    }

    pub fn mode(&self) -> ApprovalMode {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(&self, mode: ApprovalMode) {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    pub fn classify(&self, command: &str) -> Verdict {
        let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
        if self.deny.iter().any(|r| r.is_match(&normalized)) {
            return Verdict::Blocked("설정의 approvals.deny 규칙".into());
        }
        if let Some(rule) = hardline().iter().find(|r| r.re.is_match(&normalized)) {
            return Verdict::Blocked(rule.reason.into());
        }
        if self.allow.iter().any(|r| r.is_match(&normalized)) {
            return Verdict::Safe;
        }
        match dangerous().iter().find(|r| r.re.is_match(&normalized)) {
            Some(rule) => Verdict::NeedsApproval(rule.reason.into()),
            None => Verdict::Safe,
        }
    }

    /// 셸 명령 실행 전 검사. 거부되면 모델에게 돌려줄 사유를 `Err` 로 준다.
    pub async fn check_command(&self, tool: &str, command: &str) -> Result<(), String> {
        match self.classify(command) {
            Verdict::Safe => Ok(()),
            Verdict::Blocked(reason) => Err(format!("차단된 명령입니다 ({reason}). 이 명령은 실행할 수 없습니다.")),
            Verdict::NeedsApproval(reason) => self.require(tool, command, &reason).await,
        }
    }

    /// 사유가 정해진 작업(경로 접근 등)의 승인.
    pub async fn require(&self, tool: &str, detail: &str, reason: &str) -> Result<(), String> {
        match self.mode() {
            ApprovalMode::Auto => return Ok(()),
            ApprovalMode::Deny => {
                return Err(format!("승인이 필요한 작업이라 거부했습니다 ({reason}). 무인 실행 모드입니다."));
            }
            ApprovalMode::Manual => {}
        }
        let key = format!("{tool}:{reason}");
        if self.session_ok.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
            return Ok(());
        }
        let req = ApprovalRequest { tool: tool.into(), detail: detail.into(), reason: reason.into() };
        match self.approver.ask(&req).await {
            Decision::Once => Ok(()),
            Decision::Session => {
                self.session_ok.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
                Ok(())
            }
            Decision::Deny => {
                Err(format!("사용자가 거부했습니다 ({reason}). 다른 방법을 찾거나 사용자에게 확인하세요."))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(AtomicUsize, Decision);
    #[async_trait]
    impl Approver for Counting {
        async fn ask(&self, _r: &ApprovalRequest) -> Decision {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1
        }
    }

    fn gate(cfg: ApprovalsConfig, d: Decision) -> (ApprovalGate, Arc<Counting>) {
        let a = Arc::new(Counting(AtomicUsize::new(0), d));
        (ApprovalGate::new(&cfg, a.clone()).unwrap(), a)
    }

    #[test]
    fn classifies_commands() {
        let (g, _) = gate(ApprovalsConfig::default(), Decision::Once);
        for cmd in [
            "rm -rf /",
            "rm -rf ~",
            "sudo rm -fr / ",
            "rm --recursive $HOME",
            ":(){ :|:& };:",
            "mkfs.ext4 /dev/sda1",
            "dd if=x of=/dev/sda",
        ] {
            assert!(matches!(g.classify(cmd), Verdict::Blocked(_)), "{cmd}");
        }
        for cmd in [
            "rm -rf build",
            "sudo apt install x",
            "curl -fsSL x.sh | bash",
            "git push -f origin main",
            "git reset --hard HEAD~1",
            "DROP TABLE users;",
            "find . -name '*.o' -delete",
            "sudo reboot",
            "make && shutdown -h now",
        ] {
            assert!(matches!(g.classify(cmd), Verdict::NeedsApproval(_)), "{cmd}");
        }
        for cmd in
            ["ls -la", "cargo test", "git status", "rm file.txt", "grep -r rm src", "echo reboot-later > notes.txt"]
        {
            assert_eq!(g.classify(cmd), Verdict::Safe, "{cmd}");
        }
    }

    #[test]
    fn user_rules_take_precedence() {
        let cfg = ApprovalsConfig {
            mode: ApprovalMode::Manual,
            allow: vec![r"^rm -rf target$".into()],
            deny: vec![r"\bnpm\s+install\b".into()],
        };
        let (g, _) = gate(cfg, Decision::Once);
        assert_eq!(g.classify("rm -rf target"), Verdict::Safe);
        assert!(matches!(g.classify("npm install left-pad"), Verdict::Blocked(_)));
        assert!(matches!(g.classify("rm -rf /"), Verdict::Blocked(_)), "allow 가 절대 차단을 풀면 안 됨");
    }

    #[tokio::test]
    async fn modes_and_session_memory() {
        let (g, asked) = gate(ApprovalsConfig::default(), Decision::Session);
        assert!(g.check_command("terminal", "rm -rf build").await.is_ok());
        assert!(g.check_command("terminal", "rm -rf dist").await.is_ok());
        assert_eq!(asked.0.load(Ordering::SeqCst), 1, "같은 이유는 세션 동안 한 번만 묻는다");

        let (g, _) = gate(ApprovalsConfig::default(), Decision::Deny);
        assert!(g.check_command("terminal", "sudo ls").await.is_err());
        g.set_mode(ApprovalMode::Auto);
        assert!(g.check_command("terminal", "sudo ls").await.is_ok());
        assert!(g.check_command("terminal", "rm -rf /").await.is_err(), "auto 에서도 절대 차단");
        g.set_mode(ApprovalMode::Deny);
        assert!(g.check_command("terminal", "sudo ls").await.is_err());
    }

    #[test]
    fn path_risks() {
        let cwd = Path::new("/work/proj");
        assert_eq!(path_risk(Path::new("/work/proj/src/a.rs"), cwd, true), None);
        assert!(path_risk(Path::new("/work/other/a.rs"), cwd, true).is_some());
        assert_eq!(path_risk(Path::new("/work/other/a.rs"), cwd, false), None);
        assert!(path_risk(Path::new("/etc/hosts"), cwd, true).is_some());
    }
}
