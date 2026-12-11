//! `ToolResult`（对齐 `src/agent/types.ts`）。
//!
//! 刻意用「有序键值表」而不是固定字段的结构体：Node 侧是 `{ ...result, output,
//! truncated, ...(spilled ? { spilled } : {}) }` 这种展开写法，动态工具可以带
//! `images` / `usage` / `readRange` / `sandboxDenial` 等任意附加字段，而 **键序本身就是
//! 契约**（模型看到的 JSON 字节、以及 `JSON.stringify` 的比较都依赖它）。
//! `serde_json` 开了 `preserve_order`，`Map::insert` 命中已有键时保持原位——正好复刻展开语义。

use serde_json::{Map, Value};

/// 一次工具调用的结果。字段顺序即 `JSON.stringify` 的输出顺序。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolResult {
    pub fields: Map<String, Value>,
}

impl ToolResult {
    /// `{ output, ok }`（Node 的对象字面量顺序）。
    pub fn new(output: &str, ok: bool) -> Self {
        Self::from_pairs(&[
            ("output", Value::String(output.to_owned())),
            ("ok", Value::Bool(ok)),
        ])
    }

    pub fn from_pairs(entries: &[(&str, Value)]) -> Self {
        let mut fields = Map::new();
        for (key, value) in entries {
            fields.insert((*key).to_owned(), value.clone());
        }
        Self { fields }
    }

    /// 从 fixture / 动态工具返回的 JSON 对象还原（保持键序）。
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::Object(map) => Self {
                fields: map.clone(),
            },
            other => {
                let mut fields = Map::new();
                fields.insert("value".to_owned(), other.clone());
                Self { fields }
            }
        }
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    /// `JSON.stringify(result)` 的原文（数字按 `Number.prototype.toString` 输出）。
    pub fn to_json_text(&self) -> String {
        meow_context::js::stringify(&self.to_value())
    }

    pub fn output(&self) -> &str {
        self.fields
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn ok(&self) -> bool {
        self.fields
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn spilled(&self) -> Option<&str> {
        self.fields.get("spilled").and_then(Value::as_str)
    }

    /// `{ ...self, key: value }`：已有键保持原位，新键追加到末尾。
    pub fn with(&self, key: &str, value: Value) -> Self {
        let mut fields = self.fields.clone();
        fields.insert(key.to_owned(), value);
        Self { fields }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spread_keeps_existing_key_positions() {
        let base = ToolResult::from_value(&json!({
            "ok": true,
            "usage": { "inputTokens": 1 },
            "output": "body",
            "spilled": "preexisting/path.log"
        }));
        let merged = base
            .with("output", json!("shaped"))
            .with("truncated", json!(false));
        assert_eq!(
            merged.to_json_text(),
            r#"{"ok":true,"usage":{"inputTokens":1},"output":"shaped","spilled":"preexisting/path.log","truncated":false}"#
        );
    }

    #[test]
    fn new_result_is_output_then_ok() {
        assert_eq!(
            ToolResult::new("x", false).to_json_text(),
            r#"{"output":"x","ok":false}"#
        );
    }
}
