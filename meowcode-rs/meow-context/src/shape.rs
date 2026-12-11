//! 消息形状的读取助手（↔ `src/agent/types.ts` 的 `ChatMessage`）。
//!
//! Node 侧大量使用 `in` / `?.` / `typeof` 这类「形状不对就当没有」的判空，
//! Rust 里必须把同一条规则写死，否则一条脏消息就能让两边的估算分叉。

use serde_json::Value;

/// `message.role`（缺省 / 非字符串一律 `None`）。
pub fn role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

/// 字符串字段；非字符串按「没有」处理（Node 的 `typeof x === "string"`）。
pub fn string_field<'a>(message: &'a Value, key: &str) -> Option<&'a str> {
    message.get(key).and_then(Value::as_str)
}

/// 数组字段；非数组按 `undefined` 处理。
pub fn array_field<'a>(message: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    match message.get(key) {
        Some(Value::Array(items)) => Some(items),
        _ => None,
    }
}

/// 非空数组字段：对应 Node 的 `message.x?.length` 真值判断
/// （`[]`、`null`、`undefined`、非数组都算「没有」）。
pub fn non_empty_array<'a>(message: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    array_field(message, key).filter(|items| !items.is_empty())
}
