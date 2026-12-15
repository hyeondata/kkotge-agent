use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 모델에 보내는 도구 정의. `parameters` 는 JSON Schema (object) 다.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// 도구 인자를 스키마로 검증한다.
///
/// 스트리밍으로 받은 도구 입력은 잘렸거나 형식이 틀릴 수 있으므로 실행 전에 반드시 검사한다.
/// JSON Schema 전체가 아니라 이 프로젝트의 도구 스키마가 쓰는 부분집합
/// (object, required, properties 의 type, enum, array items 의 type) 만 확인한다.
pub fn validate_args(schema: &Value, args: &Value) -> Result<(), String> {
    validate_value(schema, args, "$")
}

fn validate_value(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        return Err(format!("{path}: 허용되지 않은 값 {value}"));
    }
    let Some(ty) = schema.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    let ok = match ty {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    };
    if !ok {
        return Err(format!("{path}: {ty} 타입이어야 합니다"));
    }
    match ty {
        "object" => {
            let obj = value.as_object().expect("checked");
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !obj.contains_key(key) {
                        return Err(format!("{path}: 필수 인자 `{key}` 가 없습니다"));
                    }
                }
            }
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (key, sub) in props {
                    if let Some(v) = obj.get(key)
                        && !v.is_null()
                    {
                        validate_value(sub, v, &format!("{path}.{key}"))?;
                    }
                }
                if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
                    if let Some(extra) = obj.keys().find(|k| !props.contains_key(*k)) {
                        return Err(format!("{path}: 알 수 없는 인자 `{extra}`"));
                    }
                }
            }
        }
        "array" => {
            if let Some(items) = schema.get("items") {
                for (i, v) in value.as_array().expect("checked").iter().enumerate() {
                    validate_value(items, v, &format!("{path}[{i}]"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "limit": {"type": "integer"},
                "mode": {"type": "string", "enum": ["a", "b"]},
                "items": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["path"]
        })
    }

    #[test]
    fn accepts_valid_args() {
        assert!(validate_args(&schema(), &json!({"path": "x", "limit": 3, "mode": "a"})).is_ok());
    }

    #[test]
    fn rejects_missing_required_and_wrong_types() {
        assert!(validate_args(&schema(), &json!({})).unwrap_err().contains("path"));
        assert!(validate_args(&schema(), &json!({"path": 1})).is_err());
        assert!(validate_args(&schema(), &json!({"path": "x", "limit": 1.5})).is_err());
        assert!(validate_args(&schema(), &json!({"path": "x", "mode": "c"})).is_err());
        assert!(validate_args(&schema(), &json!({"path": "x", "items": [1]})).is_err());
    }
}
