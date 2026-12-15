//! 아주 작은 robots.txt 해석기 (RFC 9309 의 핵심만).
//!
//! `User-agent: *` 와 `kkotge` 그룹의 `Allow`/`Disallow` 를 읽고, 가장 긴 규칙이 이긴다 (같으면 Allow).
//! `*` 와 끝의 `$` 를 지원한다. `Crawl-delay` 도 읽는다.

/// (Allow 여부, 경로 패턴)
type Rule = (bool, String);
/// (User-agent 목록, 규칙, Crawl-delay)
type Group = (Vec<String>, Vec<Rule>, Option<f64>);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Robots {
    rules: Vec<Rule>,
    pub crawl_delay_secs: Option<f64>,
}

impl Robots {
    pub fn parse(text: &str) -> Self {
        // 우리 이름을 위한 그룹이 있으면 그것만, 없으면 `*` 그룹.
        let mut groups: Vec<Group> = Vec::new();
        let mut in_agents = false;
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else { continue };
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim().to_string());
            match key.as_str() {
                "user-agent" => {
                    if !in_agents || groups.is_empty() {
                        groups.push((Vec::new(), Vec::new(), None));
                    }
                    groups.last_mut().expect("pushed").0.push(value.to_ascii_lowercase());
                    in_agents = true;
                }
                "allow" | "disallow" if !groups.is_empty() => {
                    in_agents = false;
                    if !value.is_empty() {
                        groups.last_mut().expect("non-empty").1.push((key == "allow", value));
                    }
                }
                "crawl-delay" if !groups.is_empty() => {
                    in_agents = false;
                    groups.last_mut().expect("non-empty").2 = value.parse().ok();
                }
                _ => {}
            }
        }
        let pick =
            |name: &str| groups.iter().find(|g| g.0.iter().any(|a| a == name || (name != "*" && a.contains(name))));
        match pick("kkotge").or_else(|| pick("*")) {
            Some((_, rules, delay)) => Self { rules: rules.clone(), crawl_delay_secs: *delay },
            None => Self::default(),
        }
    }

    /// 경로(+쿼리)를 가져와도 되는지.
    pub fn allowed(&self, path: &str) -> bool {
        let mut best: Option<(usize, bool)> = None;
        for (allow, pattern) in &self.rules {
            if matches(pattern, path) {
                let len = pattern.len();
                best = match best {
                    Some((l, a)) if l > len || (l == len && a) => Some((l, a)),
                    _ => Some((len, *allow)),
                };
            }
        }
        best.is_none_or(|(_, allow)| allow)
    }
}

fn matches(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut pos = 0;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            if !path.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if let Some(found) = path[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    !anchored || pos == path.len() || (parts.last().is_some_and(|p| p.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_and_precedence() {
        let r = Robots::parse(
            "User-agent: Googlebot\nDisallow: /\n\nUser-agent: *\nDisallow: /private/\nAllow: /private/public.html\nDisallow: /*.pdf$\nCrawl-delay: 2\n",
        );
        assert!(r.allowed("/docs/intro.html"));
        assert!(!r.allowed("/private/x"));
        assert!(r.allowed("/private/public.html"));
        assert!(!r.allowed("/files/a.pdf"));
        assert!(r.allowed("/files/a.pdf?x=1"));
        assert_eq!(r.crawl_delay_secs, Some(2.0));
    }

    #[test]
    fn own_group_wins_and_empty_allows_everything() {
        let r = Robots::parse("User-agent: *\nDisallow: /\n\nUser-agent: kkotge\nDisallow: /tmp/\n");
        assert!(r.allowed("/docs/"));
        assert!(!r.allowed("/tmp/a"));
        assert!(Robots::parse("").allowed("/anything"));
        assert!(Robots::parse("User-agent: *\nDisallow:\n").allowed("/x"));
    }

    #[test]
    fn grouped_user_agents_share_rules() {
        let r = Robots::parse("User-agent: a\nUser-agent: *\nDisallow: /x\n");
        assert!(!r.allowed("/x/y"));
    }
}
