//! `tools/call` 결과를 모델에게 줄 텍스트로.

use serde_json::Value;

/// (텍스트, 오류 여부). 텍스트 블록은 그대로, 이미지·오디오는 자리 표시, 리소스는 본문이나 URI.
/// 내용 블록이 없으면 `structuredContent` 를 JSON 으로 보여 준다.
pub fn format_result(result: &Value) -> (String, bool) {
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut parts: Vec<String> = Vec::new();
    for block in result.get("content").and_then(Value::as_array).into_iter().flatten() {
        let s = |k: &str| block.get(k).and_then(Value::as_str).unwrap_or("");
        match s("type") {
            "text" => parts.push(s("text").to_string()),
            kind @ ("image" | "audio") => {
                let bytes = s("data").len() / 4 * 3;
                parts.push(format!("[{kind} {} 약 {bytes} 바이트, 텍스트로 표시할 수 없어 생략]", s("mimeType")));
            }
            "resource" => {
                let r = &block["resource"];
                let uri = r.get("uri").and_then(Value::as_str).unwrap_or("");
                match r.get("text").and_then(Value::as_str) {
                    Some(text) => parts.push(format!("[리소스 {uri}]\n{text}")),
                    None => parts.push(format!("[리소스 {uri}: 바이너리, 생략]")),
                }
            }
            "resource_link" => {
                let name = s("name");
                parts.push(format!("[리소스 링크 {name}: {}]", s("uri")).replace(" : ", ": "));
            }
            other => parts.push(format!("[알 수 없는 내용 형식 `{other}`]")),
        }
    }
    if parts.is_empty()
        && let Some(sc) = result.get("structuredContent").filter(|v| !v.is_null())
    {
        parts.push(serde_json::to_string_pretty(sc).unwrap_or_default());
    }
    let text = if parts.is_empty() {
        if is_error {
            "MCP 도구가 오류를 보고했습니다 (내용 없음)".into()
        } else {
            "(결과 없음)".into()
        }
    } else {
        parts.join("\n")
    };
    (text, is_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_blocks() {
        let r = json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
            {"type": "resource_link", "uri": "file:///b", "name": "b"},
        ]});
        let (t, err) = format_result(&r);
        assert!(!err);
        assert_eq!(
            t,
            "hello\n[image image/png 약 3 바이트, 텍스트로 표시할 수 없어 생략]\n[리소스 file:///a.txt]\nbody\n[리소스 링크 b: file:///b]"
        );
    }

    #[test]
    fn structured_and_errors() {
        let (t, err) = format_result(&json!({"content": [], "structuredContent": {"n": 1}}));
        assert!(!err && t.contains("\"n\": 1"));
        let (t, err) = format_result(&json!({"content": [{"type": "text", "text": "boom"}], "isError": true}));
        assert!(err && t == "boom");
        assert_eq!(format_result(&json!({})).0, "(결과 없음)");
    }
}
