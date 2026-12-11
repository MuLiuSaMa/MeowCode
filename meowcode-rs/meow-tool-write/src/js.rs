//! 与 JavaScript 语义对齐的入参转换与 UTF-16 切片。
//!
//! `executeTool` 的入参是 `unknown`，Node 用 `String(...)` / `Boolean(...)` / `??` 把它们
//! 掰成可用值——`path: 5` 会变成 `"5"`，`force: "false"` 是**真**，`content: null` 变空串。
//! 这些都不是「正常调用」，但模型确实会这么发；口径分叉一次，契约就红一片。
//!
//! 偏移一律按 UTF-16 码元：`notFoundHint` 里的 `slice(0, 200)` / `slice(0, 4000)` /
//! `slice(0, 60)` 都是 `String.prototype.slice`，差一个码元就把中文切碎。

use serde_json::Value;

use meow_store::js::utf16_len;

/// `field(args, key)`：只有对象才有字段；`undefined`（缺字段）与 `null` 由调用方区分。
pub fn field<'a>(input: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    match input {
        Some(Value::Object(map)) => map.get(key),
        _ => None,
    }
}

/// `String(number)` 的常用子集：NaN / ±Infinity / 整数 / 最短往返小数。
fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if value == 0.0 {
        // String(-0) 是 "0"，Rust 的 Display 会给 "-0"
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    format!("{value}")
}

/// `String(value)`；`undefined`（入参缺字段）变成字符串 `"undefined"`。
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(true)) => "true".to_owned(),
        Some(Value::Bool(false)) => "false".to_owned(),
        Some(Value::Number(number)) => js_number_to_string(number.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(text)) => text.clone(),
        // `Array.prototype.toString` = join(",")，null / undefined 元素变空串
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

/// `String(value ?? fallback)`：`undefined` 与 `null` 都落到 fallback。
pub fn js_string_or(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_owned(),
        Some(other) => js_string(Some(other)),
    }
}

/// `Boolean(value)`。
pub fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => {
            let number = number.as_f64().unwrap_or(f64::NAN);
            number != 0.0 && !number.is_nan()
        }
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// UTF-16 码元偏移 → 字节偏移；落在代理对中间时回落到该字符的起点。
fn byte_at(text: &str, offset: usize) -> usize {
    let mut units = 0usize;
    for (byte, ch) in text.char_indices() {
        if units >= offset {
            return byte;
        }
        units += ch.len_utf16();
        if units > offset {
            return byte;
        }
    }
    text.len()
}

/// `text.slice(start, end)`（UTF-16 码元，含 Node 的越界钳制与 start > end 交换）。
pub fn slice_utf16(text: &str, start: usize, end: usize) -> String {
    let len = utf16_len(text);
    let mut start = start.min(len);
    let mut end = end.min(len);
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    text[byte_at(text, start)..byte_at(text, end)].to_owned()
}

/// `text.slice(0, end)`。
pub fn slice_head_utf16(text: &str, end: usize) -> String {
    slice_utf16(text, 0, end)
}

/// `content.split(/\r?\n/)`：只在 `\n`（可带一个前置 `\r`）处切，落单的 `\r` 不算换行。
pub fn split_crlf_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            let end = if index > start && bytes[index - 1] == b'\r' {
                index - 1
            } else {
                index
            };
            lines.push(&text[start..end]);
            index += 1;
            start = index;
        } else {
            index += 1;
        }
    }
    lines.push(&text[start..]);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undefined_stringifies_like_javascript() {
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&Value::Null)), "null");
        assert_eq!(js_string(Some(&serde_json::json!(5))), "5");
        assert_eq!(js_string(Some(&serde_json::json!([]))), "");
        assert_eq!(js_string(Some(&serde_json::json!([1, null, 2]))), "1,,2");
        assert_eq!(js_string(Some(&serde_json::json!({}))), "[object Object]");
        assert_eq!(js_string_or(Some(&Value::Null), ""), "");
        assert_eq!(js_string_or(None, ""), "");
    }

    #[test]
    fn truthiness_follows_boolean() {
        assert!(!js_truthy(None));
        assert!(!js_truthy(Some(&serde_json::json!(0))));
        assert!(!js_truthy(Some(&serde_json::json!(""))));
        assert!(js_truthy(Some(&serde_json::json!("false"))));
        assert!(js_truthy(Some(&serde_json::json!([]))));
    }

    #[test]
    fn utf16_slices_count_surrogate_pairs_as_two_units() {
        assert_eq!(slice_head_utf16("a😀b", 2), "a");
        assert_eq!(slice_head_utf16("a😀b", 3), "a😀");
        assert_eq!(slice_head_utf16("中文", 1), "中");
    }

    #[test]
    fn splitting_keeps_lone_carriage_returns_inside_a_line() {
        assert_eq!(split_crlf_lines("a\r\nb\rc\n"), vec!["a", "b\rc", ""]);
        assert_eq!(split_crlf_lines(""), vec![""]);
    }
}
