//! MCP 的 `inputSchema` 清洗与 `ToolDefinition` 组装。
//!
//! 对齐 `src/plugins/mcp.ts` 的 `sanitizeMcpSchema` / `toToolDefinition`。
//!
//! 为什么清洗：MCP server 常把整篇 README 塞进 `description`、把 `$schema` / `examples` /
//! `$comment` 这类模型不读的关键字也一起发过来，而这些字节每轮都随工具目录计费。
//! 保留下来的约束（`$defs` / `$ref` / `enum` / `const` / `required` / `format` / `pattern` /
//! `minimum` / `maximum` / `default`）是模型填参数真正需要的东西。

use serde_json::{Map, Value};

use crate::js::is_truthy;
use crate::text::clip_mcp_text;

/// MCP 工具描述上限（240 字符 ≈ 60 token）。
pub const MAX_MCP_TOOL_DESCRIPTION_CHARS: usize = 240;
/// 字段级描述上限。
pub const MAX_MCP_PROPERTY_DESCRIPTION_CHARS: usize = 120;
/// schema 递归深度上限：超过就只留类型。
pub const MCP_SCHEMA_MAX_DEPTH: usize = 3;

/// 纯噪音的 JSON Schema 关键字。
const MCP_SCHEMA_DROP_KEYS: [&str; 6] = [
    "$schema",
    "$id",
    "$comment",
    "examples",
    "example",
    "deprecated",
];

fn is_dropped_key(key: &str) -> bool {
    MCP_SCHEMA_DROP_KEYS.contains(&key)
}

/// `sanitizeMcpSchema(node, depth)`。
///
/// - 非对象（null / 标量 / 数组）原样返回；
/// - `depth >= 3` 只留 `{ type }`（`type` 不是字符串就留空对象）；
/// - 其余按键序遍历：删噪音键、删布尔形态的 `additionalProperties`、
///   `title` 与 `description` 同时存在时删 `title`、`description` 裁到字段预算，
///   `properties` / `items` / `not` / `anyOf` / `oneOf` / `allOf` / `$defs` / `definitions`
///   递归下去，其余键原样保留。
pub fn sanitize_mcp_schema(node: &Value, depth: usize) -> Value {
    let Some(source) = node.as_object() else {
        return node.clone();
    };
    if depth >= MCP_SCHEMA_MAX_DEPTH {
        return match source.get("type") {
            Some(Value::String(kind)) => {
                let mut out = Map::new();
                out.insert("type".to_owned(), Value::String(kind.clone()));
                Value::Object(out)
            }
            _ => Value::Object(Map::new()),
        };
    }

    let has_string_description = matches!(source.get("description"), Some(Value::String(_)));
    let mut out = Map::new();
    for (key, value) in source {
        if is_dropped_key(key) {
            continue;
        }
        // 布尔形态只是「禁止额外字段」的提示，模型不需要；对象形态表示 map，语义不能丢
        if key == "additionalProperties" && value.is_boolean() {
            continue;
        }
        // title 与 description 同时存在时 title 只是重复信息
        if key == "title" && has_string_description {
            continue;
        }
        if key == "description" && value.is_string() {
            let text = value.as_str().unwrap_or_default();
            out.insert(
                key.clone(),
                Value::String(clip_mcp_text(text, MAX_MCP_PROPERTY_DESCRIPTION_CHARS)),
            );
            continue;
        }
        if key == "properties" && value.is_object() {
            let mut properties = Map::new();
            for (name, child) in value.as_object().expect("刚判过是对象") {
                properties.insert(name.clone(), sanitize_mcp_schema(child, depth + 1));
            }
            out.insert(key.clone(), Value::Object(properties));
            continue;
        }
        if (key == "items" || key == "not") && value.is_object() {
            // 数组形态的 items 会被 `sanitizeMcpSchema` 原样返回（Array.isArray 早退）
            out.insert(key.clone(), sanitize_mcp_schema(value, depth + 1));
            continue;
        }
        if (key == "anyOf" || key == "oneOf" || key == "allOf") && value.is_array() {
            let items = value
                .as_array()
                .expect("刚判过是数组")
                .iter()
                .map(|item| sanitize_mcp_schema(item, depth + 1))
                .collect();
            out.insert(key.clone(), Value::Array(items));
            continue;
        }
        if (key == "$defs" || key == "definitions") && value.is_object() {
            let mut defs = Map::new();
            for (name, child) in value.as_object().expect("刚判过是对象") {
                defs.insert(name.clone(), sanitize_mcp_schema(child, depth + 1));
            }
            out.insert(key.clone(), Value::Object(defs));
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

/// `toToolDefinition(name, description, schema)`。
///
/// 产物键序固定：`{ type, function: { name, description, parameters: { type, properties, required? } } }`。
/// `required` 只在过滤掉非字符串后仍有内容时才出现（Node 的条件展开）。
pub fn to_tool_definition(name: &str, description: &str, schema: Option<&Value>) -> Value {
    let raw_properties = schema
        .and_then(|schema| schema.get("properties"))
        // `typeof x === "object"`：数组也算（Node 会把数组原样带进 properties）
        .filter(|value| is_truthy(value) && matches!(value, Value::Object(_) | Value::Array(_)))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    let mut wrapper = Map::new();
    wrapper.insert("type".to_owned(), Value::String("object".to_owned()));
    wrapper.insert("properties".to_owned(), raw_properties);
    let sanitized = sanitize_mcp_schema(&Value::Object(wrapper), 0);

    let required: Vec<Value> = schema
        .and_then(|schema| schema.get("required"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_string())
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let mut parameters = Map::new();
    parameters.insert("type".to_owned(), Value::String("object".to_owned()));
    parameters.insert(
        "properties".to_owned(),
        sanitized
            .get("properties")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    if !required.is_empty() {
        parameters.insert("required".to_owned(), Value::Array(required));
    }

    let mut function = Map::new();
    function.insert("name".to_owned(), Value::String(name.to_owned()));
    function.insert(
        "description".to_owned(),
        Value::String(clip_mcp_text(description, MAX_MCP_TOOL_DESCRIPTION_CHARS)),
    );
    function.insert("parameters".to_owned(), Value::Object(parameters));

    let mut out = Map::new();
    out.insert("type".to_owned(), Value::String("function".to_owned()));
    out.insert("function".to_owned(), Value::Object(function));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn noise_keys_go_and_constraints_stay() {
        let definition = to_tool_definition(
            "mcp__x__y",
            "desc",
            Some(&json!({
                "type": "object",
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "title": "Payload",
                "properties": {
                    "mode": {
                        "type": "string",
                        "title": "Mode",
                        "description": "How to run it.",
                        "enum": ["fast", "safe"],
                        "examples": ["fast"],
                        "$comment": "internal"
                    },
                    "nested": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "level": { "type": "integer", "minimum": 1, "default": 2, "description": "Depth." }
                        }
                    }
                },
                "required": ["mode"]
            })),
        );
        let parameters = &definition["function"]["parameters"];
        assert!(parameters.get("$schema").is_none());
        assert!(parameters.get("title").is_none());
        assert_eq!(parameters["required"], json!(["mode"]));
        let mode = &parameters["properties"]["mode"];
        assert_eq!(mode["enum"], json!(["fast", "safe"]));
        assert!(mode.get("examples").is_none());
        assert!(mode.get("$comment").is_none());
        // 有 description 时 title 是重复信息
        assert!(mode.get("title").is_none());
        let nested = &parameters["properties"]["nested"];
        assert!(nested.get("additionalProperties").is_none());
        assert_eq!(nested["properties"]["level"]["minimum"], json!(1));
        assert_eq!(nested["properties"]["level"]["default"], json!(2));
    }

    #[test]
    fn depth_beyond_three_keeps_only_the_type() {
        let deep = json!({
            "type": "object",
            "properties": {
                "a": { "type": "object", "properties": {
                    "b": { "type": "object", "properties": {
                        "c": { "type": "object", "properties": {
                            "d": { "type": "string", "description": "too deep to matter" }
                        }}
                    }}
                }}
            }
        });
        let definition = to_tool_definition("mcp__x__deep", "desc", Some(&deep));
        let properties = &definition["function"]["parameters"]["properties"];
        let c = &properties["a"]["properties"]["b"]["properties"]["c"];
        assert_eq!(c, &json!({ "type": "object" }));
        let text = serde_json::to_string(&definition["function"]["parameters"]).expect("可序列化");
        assert!(!text.contains("too deep to matter"));
    }

    #[test]
    fn missing_schema_yields_an_empty_object_parameters() {
        let definition = to_tool_definition("mcp__x__y", "desc", None);
        assert_eq!(
            definition["function"]["parameters"],
            json!({ "type": "object", "properties": {} })
        );
        // required 里混进非字符串：逐条过滤；过滤完为空就不出现 required 键
        let all_filtered = to_tool_definition(
            "mcp__x__y",
            "desc",
            Some(&json!({ "type": "string", "required": [1, null] })),
        );
        assert!(
            all_filtered["function"]["parameters"]
                .get("required")
                .is_none()
        );
        let mixed = to_tool_definition(
            "mcp__x__y",
            "desc",
            Some(&json!({ "required": ["a", 1, null] })),
        );
        assert_eq!(mixed["function"]["parameters"]["required"], json!(["a"]));
    }

    #[test]
    fn key_order_is_type_properties_required() {
        let definition = to_tool_definition(
            "n",
            "d",
            Some(&json!({ "properties": { "a": { "type": "string" } }, "required": ["a"] })),
        );
        let text = serde_json::to_string(&definition).expect("可序列化");
        assert_eq!(
            text,
            r#"{"type":"function","function":{"name":"n","description":"d","parameters":{"type":"object","properties":{"a":{"type":"string"}},"required":["a"]}}}"#
        );
    }

    #[test]
    fn non_objects_pass_through_untouched() {
        assert_eq!(sanitize_mcp_schema(&json!(null), 0), json!(null));
        assert_eq!(sanitize_mcp_schema(&json!("x"), 0), json!("x"));
        assert_eq!(sanitize_mcp_schema(&json!([1, 2]), 0), json!([1, 2]));
        // items 是数组：`sanitizeMcpSchema` 早退，整段原样保留
        let out = sanitize_mcp_schema(&json!({ "items": [{ "type": "string" }] }), 0);
        assert_eq!(out, json!({ "items": [{ "type": "string" }] }));
    }
}
