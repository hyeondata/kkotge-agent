//! 채팅 메시지 다루기: 명령 해석, 긴 답 나누기.

/// 채팅에서 받는 명령. `/` 와 `!` 둘 다 받는다 (슬랙은 `/` 로 시작하면 슬래시 명령으로 가로채므로 `!` 를 쓴다).
#[derive(Debug, PartialEq, Eq)]
pub enum Command<'a> {
    Help,
    New,
    Stop,
    Status,
    /// 승인 답: 한 번 / 이 대화 동안 / 거부
    Approve(Answer),
    /// `/<스킬> 요청`
    Skill {
        name: &'a str,
        rest: &'a str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Once,
    Session,
    Deny,
}

/// 승인을 기다리는 중일 때 "예/아니오" 같은 맨 단어도 답으로 받는다.
pub fn parse_answer(text: &str) -> Option<Answer> {
    let t = text.trim().trim_start_matches(['/', '!']).to_lowercase();
    match t.as_str() {
        "yes" | "y" | "ok" | "승인" | "허용" | "예" | "네" => Some(Answer::Once),
        "always" | "session" | "세션" | "계속허용" | "항상" => Some(Answer::Session),
        "no" | "n" | "deny" | "거부" | "아니오" | "아니요" => Some(Answer::Deny),
        _ => None,
    }
}

pub fn parse_command(text: &str) -> Option<Command<'_>> {
    let t = text.trim();
    let body = t.strip_prefix('/').or_else(|| t.strip_prefix('!'))?;
    let (name, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
    // 텔레그램 그룹: /new@봇이름
    let name = name.split('@').next().unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    Some(match name.to_lowercase().as_str() {
        "help" | "start" | "도움말" => Command::Help,
        "new" | "reset" | "새대화" => Command::New,
        "stop" | "cancel" | "중단" => Command::Stop,
        "status" | "상태" => Command::Status,
        other => match parse_answer(other) {
            Some(a) => Command::Approve(a),
            None => Command::Skill { name, rest: rest.trim() },
        },
    })
}

pub const HELP: &str = "kkotge 게이트웨이\n\
메시지를 보내면 에이전트가 답합니다 (파일·명령·웹 도구 사용).\n\
/new 새 대화 · /stop 진행 중인 응답 중단 · /status 상태\n\
위험한 명령은 실행 전에 묻습니다: yes(한 번) · always(이 대화 동안) · no(거부)\n\
/<스킬> 요청 으로 스킬 실행. 슬랙에서는 / 대신 ! 를 쓰세요 (예: !new).";

/// `max` 글자 이하 조각으로 나눈다. 가능하면 빈 줄 → 줄바꿈 → 공백에서 자른다.
pub fn split_message(text: &str, max: usize) -> Vec<String> {
    let max = max.max(16);
    let mut out = Vec::new();
    let mut rest = text.trim();
    while rest.chars().count() > max {
        let cut_byte = rest.char_indices().nth(max).map(|(i, _)| i).unwrap_or(rest.len());
        let window = &rest[..cut_byte];
        let at = ["\n\n", "\n", " "]
            .iter()
            .find_map(|sep| window.rfind(sep).filter(|&i| i > cut_byte / 2).map(|i| i + sep.len()))
            .unwrap_or(cut_byte);
        out.push(rest[..at].trim_end().to_string());
        rest = rest[at..].trim_start();
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

/// 슬랙 멘션 `<@U123>` 을 지운다.
pub fn strip_slack_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<@") {
        out.push_str(&rest[..start]);
        match rest[start..].find('>') {
            Some(end) => rest = &rest[start + end + 1..],
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        assert_eq!(parse_command("/new"), Some(Command::New));
        assert_eq!(parse_command("!stop"), Some(Command::Stop));
        assert_eq!(parse_command("/new@kkotge_bot"), Some(Command::New));
        assert_eq!(parse_command("/yes"), Some(Command::Approve(Answer::Once)));
        assert_eq!(parse_command("!always"), Some(Command::Approve(Answer::Session)));
        assert_eq!(parse_command("/deploy staging 에"), Some(Command::Skill { name: "deploy", rest: "staging 에" }));
        assert_eq!(parse_command("안녕"), None);
        assert_eq!(parse_command("/"), None);
        assert_eq!(parse_answer("  네 "), Some(Answer::Once));
        assert_eq!(parse_answer("NO"), Some(Answer::Deny));
        assert_eq!(parse_answer("no thanks"), None);
    }

    #[test]
    fn splitting() {
        assert_eq!(split_message("짧음", 100), vec!["짧음"]);
        let text = format!("{}\n\n{}", "가".repeat(30), "나".repeat(30));
        let parts = split_message(&text, 40);
        assert_eq!(parts, vec!["가".repeat(30), "나".repeat(30)]);
        let long = "x".repeat(100);
        let parts = split_message(&long, 30);
        assert!(parts.iter().all(|p| p.chars().count() <= 30));
        assert_eq!(parts.concat(), long);
    }

    #[test]
    fn slack_mentions() {
        assert_eq!(strip_slack_mentions("<@U123ABC> 빌드  해줘"), "빌드 해줘");
        assert_eq!(strip_slack_mentions("a <@U1> b <@U2>"), "a b");
        assert_eq!(strip_slack_mentions("깨진 <@U1"), "깨진 <@U1");
    }
}
