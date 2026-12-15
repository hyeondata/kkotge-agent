use std::collections::HashMap;
use std::path::Path;

/// 비밀값 조회. 프로세스 환경변수가 `.env` 보다 우선한다.
///
/// `.env` 값은 프로세스 환경에 넣지 않는다. 그래야 터미널 도구가 띄우는 자식 프로세스로
/// API 키가 새어 나가지 않는다.
#[derive(Clone, Debug, Default)]
pub struct Secrets {
    file: HashMap<String, String>,
}

impl Secrets {
    pub fn load(path: &Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Self { file: parse_dotenv(&text) }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn from_map(file: HashMap<String, String>) -> Self {
        Self { file }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| self.file.get(key).filter(|v| !v.is_empty()).cloned())
    }

    /// 마스킹할 비밀값 목록 (출력 레닥션용).
    pub fn values(&self) -> impl Iterator<Item = &str> {
        self.file.values().map(String::as_str).filter(|v| v.len() >= 8)
    }
}

/// `KEY=VALUE` 형식. `#` 주석, `export ` 접두, 따옴표를 처리한다.
pub fn parse_dotenv(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        let mut value = value.trim();
        let quoted = value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')));
        if quoted {
            value = &value[1..value.len() - 1];
        } else if let Some(idx) = value.find(" #") {
            value = value[..idx].trim_end();
        }
        if !key.is_empty() {
            out.insert(key.to_string(), value.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_forms() {
        let m = parse_dotenv(
            "# c\nA=1\nexport B=\"two words\"\nC='x=y'\nD=val # comment\n\nbroken line\nE=\n",
        );
        assert_eq!(m["A"], "1");
        assert_eq!(m["B"], "two words");
        assert_eq!(m["C"], "x=y");
        assert_eq!(m["D"], "val");
        assert_eq!(m["E"], "");
        assert!(!m.contains_key("broken line"));
    }

    #[test]
    fn empty_values_are_treated_as_missing() {
        let s = Secrets::from_map(HashMap::from([("RAGENT_TEST_EMPTY_KEY".into(), String::new())]));
        assert_eq!(s.get("RAGENT_TEST_EMPTY_KEY"), None);
    }
}
