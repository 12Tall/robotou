//! A small validator for the tool input schemas robotou defines. It understands `type`
//! (`object`, `string`, `integer`, `number`, `boolean`, `null`, `array`), `properties`,
//! `required`, `items` and `additionalProperties: false`. Anything else in a schema is ignored
//! (so are other types), so this is not a full JSON Schema implementation: tools from plugins
//! and MCP servers check their own input too.

use serde_json::Value;

/// Checks `input` against `schema`. The error names the failing path, for example
/// `input.start_line: expected integer, got string`.
pub fn validate(schema: &Value, input: &Value) -> Result<(), String> {
    check(schema, input, "input")
}

fn check(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Some(ty) = schema.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    match ty {
        "object" => check_object(schema, value, path),
        "string" => match value {
            Value::String(_) => Ok(()),
            _ => Err(mismatch(path, "string", value)),
        },
        "boolean" => match value {
            Value::Bool(_) => Ok(()),
            _ => Err(mismatch(path, "boolean", value)),
        },
        "integer" => match value {
            Value::Number(n) if n.is_i64() || n.is_u64() => Ok(()),
            _ => Err(mismatch(path, "integer", value)),
        },
        "array" => {
            let Value::Array(items) = value else {
                return Err(mismatch(path, "array", value));
            };
            match schema.get("items") {
                Some(item_schema) => items
                    .iter()
                    .enumerate()
                    .try_for_each(|(i, item)| check(item_schema, item, &format!("{path}[{i}]"))),
                None => Ok(()),
            }
        }
        "number" => match value {
            Value::Number(_) => Ok(()),
            _ => Err(mismatch(path, "number", value)),
        },
        "null" => match value {
            Value::Null => Ok(()),
            _ => Err(mismatch(path, "null", value)),
        },
        // A type this validator does not know, in a schema from a plugin or an MCP server: not
        // checked here; the tool checks its own input.
        _ => Ok(()),
    }
}

fn check_object(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Value::Object(map) = value else {
        return Err(mismatch(path, "object", value));
    };
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(name) {
                return Err(format!("{path}: missing required field '{name}'"));
            }
        }
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let forbid_extra = schema.get("additionalProperties") == Some(&Value::Bool(false));
    for (key, val) in map {
        match properties.and_then(|p| p.get(key)) {
            Some(prop_schema) => check(prop_schema, val, &format!("{path}.{key}"))?,
            None if forbid_extra => return Err(format!("{path}: unknown field '{key}'")),
            None => {}
        }
    }
    Ok(())
}

fn mismatch(path: &str, expected: &str, got: &Value) -> String {
    format!("{path}: expected {expected}, got {}", json_kind(got))
}

fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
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
                "start_line": {"type": "integer"},
                "dry": {"type": "boolean"},
                "tags": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    #[test]
    fn accepts_valid_input() {
        let input = json!({"path": "a.rs", "start_line": 3, "dry": true, "tags": ["x", "y"]});
        assert_eq!(validate(&schema(), &input), Ok(()));
        assert_eq!(validate(&schema(), &json!({"path": "a"})), Ok(()));
    }

    #[test]
    fn missing_required_field() {
        let err = validate(&schema(), &json!({"start_line": 1})).unwrap_err();
        assert_eq!(err, "input: missing required field 'path'");
    }

    #[test]
    fn wrong_type_names_path() {
        let err = validate(&schema(), &json!({"path": "a", "start_line": "3"})).unwrap_err();
        assert_eq!(err, "input.start_line: expected integer, got string");
    }

    #[test]
    fn float_is_not_an_integer() {
        let err = validate(&schema(), &json!({"path": "a", "start_line": 1.5})).unwrap_err();
        assert_eq!(err, "input.start_line: expected integer, got number");
    }

    #[test]
    fn boolean_and_null_checks() {
        let err = validate(&schema(), &json!({"path": "a", "dry": "yes"})).unwrap_err();
        assert_eq!(err, "input.dry: expected boolean, got string");
        let err = validate(&schema(), &json!({"path": null})).unwrap_err();
        assert_eq!(err, "input.path: expected string, got null");
    }

    #[test]
    fn array_items_are_checked() {
        let err = validate(&schema(), &json!({"path": "a", "tags": ["x", 2]})).unwrap_err();
        assert_eq!(err, "input.tags[1]: expected string, got number");
    }

    #[test]
    fn additional_properties_are_rejected() {
        let err = validate(&schema(), &json!({"path": "a", "extra": 1})).unwrap_err();
        assert_eq!(err, "input: unknown field 'extra'");
    }

    #[test]
    fn additional_properties_allowed_when_not_false() {
        let s = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        assert_eq!(validate(&s, &json!({"a": "x", "b": 1})), Ok(()));
    }

    #[test]
    fn non_object_input_is_rejected() {
        let err = validate(&schema(), &json!("path")).unwrap_err();
        assert_eq!(err, "input: expected object, got string");
        let err = validate(&schema(), &Value::Null).unwrap_err();
        assert_eq!(err, "input: expected object, got null");
    }

    #[test]
    fn empty_object_schema_accepts_only_empty_object_when_closed() {
        let s = json!({"type": "object", "properties": {}, "additionalProperties": false});
        assert_eq!(validate(&s, &json!({})), Ok(()));
        assert!(validate(&s, &json!({"x": 1})).is_err());
    }

    #[test]
    fn numbers_and_null_are_checked_and_other_types_are_left_to_the_tool() {
        let number = json!({"type": "number"});
        assert!(validate(&number, &json!(1.5)).is_ok());
        assert!(validate(&number, &json!(2)).is_ok());
        assert!(validate(&number, &json!("2"))
            .unwrap_err()
            .contains("expected number"));
        assert!(validate(&json!({"type": "null"}), &json!(null)).is_ok());
        assert!(validate(&json!({"type": "null"}), &json!(0)).is_err());
        // A schema from an MCP server may use what this validator does not know.
        assert!(validate(&json!({"type": "date-ish"}), &json!("x")).is_ok());
    }
}
