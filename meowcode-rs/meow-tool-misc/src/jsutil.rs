//! 与 JS 语义对齐的小工具：字符串化、数字、UTF-16 切片。
//!
//! 单独成模块是因为本批工具里有四五个地方都要「按 `String.prototype.length` 算长度、
//! 按 `String(x)` 拼文案」——这些口径在 meow-store::js 里已经钉死并有单测，这里只做
//! 转发与补齐（`String(value)` 与 `Number(value)` 这两个 JS 独有的转换）。

use serde_json::Value;

pub use meow_store::js::{is_js_space, trim_js, utf16_len};

/// `String(value)`：null / 缺省在调用方用 `??` 挡掉，这里只管转换本身。
///
/// - 字符串原样
/// - 数字按 JS 的 `Number.prototype.toString`
/// - 布尔 `true` / `false`
/// - 数组按 `Array.prototype.join(",")`（`null` 元素变空串）
/// - 对象一律 `[object Object]`
pub fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.as_f64().map(js_number_to_string).unwrap_or_default(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".to_owned(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `String(value ?? "")`：工具入参里最常见的写法。
pub fn js_string_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(other) => js_string(other),
    }
}

/// `Number(value)`：缺省 / 非数字字符串 → NaN；`null` → 0；布尔 → 1/0；数组按 `join` 后再转。
pub fn js_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => parse_js_number(text),
        Some(Value::Array(_)) => parse_js_number(&js_string(value.unwrap())),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// JS 的字符串 → 数字：首尾空白忽略，十六进制 / 八进制 / 二进制字面量与 `Infinity` 都认，
/// 其余一律 NaN（空串与纯空白是 0）。
fn parse_js_number(text: &str) -> f64 {
    let trimmed = trim_js(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    if let Some(rest) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u64::from_str_radix(rest, 16)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(rest) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        return u64::from_str_radix(rest, 8)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(rest) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        return u64::from_str_radix(rest, 2)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust 的 parse 接受 "inf" / "nan" / "1_000"，JS 不认：先挡掉。
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.contains("inf") || lowered.contains("nan") || trimmed.contains('_') {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// `String(number)`：整数直出；`|x| ≥ 1e21` 或 `< 1e-6` 用科学计数法（JS 的 `1e+21`）。
pub fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let magnitude = value.abs();
    if value.fract() == 0.0 && magnitude < 1e21 {
        return format!("{value:.0}");
    }
    if magnitude >= 1e21 || magnitude < 1e-6 {
        let exponent = format!("{value:e}");
        return match exponent.split_once('e') {
            Some((mantissa, power)) => {
                let power: i32 = power.parse().unwrap_or(0);
                format!(
                    "{mantissa}e{}{}",
                    if power < 0 { "-" } else { "+" },
                    power.abs()
                )
            }
            None => exponent,
        };
    }
    format!("{value}")
}

/// `text.slice(0, limit)`：按 UTF-16 码元切，落单的代理项按 U+FFFD 还原
/// （Node 会留一个孤立代理项；这里与 meow-store 的口径一致）。
pub fn slice_utf16(text: &str, limit: usize) -> String {
    if utf16_len(text) <= limit {
        return text.to_owned();
    }
    let units: Vec<u16> = text.encode_utf16().take(limit).collect();
    String::from_utf16_lossy(&units)
}

/// `text.slice(start)`：从第 `start` 个码元切到结尾。
pub fn slice_utf16_from(text: &str, start: usize) -> String {
    if start == 0 {
        return text.to_owned();
    }
    let units: Vec<u16> = text.encode_utf16().skip(start).collect();
    String::from_utf16_lossy(&units)
}

/// `text.slice(start, end)`。
pub fn slice_utf16_range(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let start = start.min(units.len());
    let end = end.min(units.len()).max(start);
    String::from_utf16_lossy(&units[start..end])
}

/// `text.replace(/\s+$/, "")`：剥掉尾随的 JS 空白。
pub fn trim_end_js(text: &str) -> &str {
    text.trim_end_matches(is_js_space)
}

/// `text.replace(/\s+/g, " ").trim()`。
pub fn collapse_js_space(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = false;
    for c in text.chars() {
        if is_js_space(c) {
            pending = true;
            continue;
        }
        if pending && !out.is_empty() {
            out.push(' ');
        }
        pending = false;
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn string_conversion_matches_js() {
        assert_eq!(js_string(&json!(123)), "123");
        assert_eq!(js_string(&json!(1.5)), "1.5");
        assert_eq!(js_string(&json!(true)), "true");
        assert_eq!(js_string(&json!(null)), "null");
        assert_eq!(js_string(&json!([1, null, "a"])), "1,,a");
        assert_eq!(js_string(&json!({})), "[object Object]");
        assert_eq!(js_string_or_empty(None), "");
        assert_eq!(js_string_or_empty(Some(&json!(null))), "");
    }

    #[test]
    fn number_conversion_matches_js() {
        assert!(js_number(None).is_nan());
        assert_eq!(js_number(Some(&json!(null))), 0.0);
        assert_eq!(js_number(Some(&json!(true))), 1.0);
        assert_eq!(js_number(Some(&json!("2"))), 2.0);
        assert_eq!(js_number(Some(&json!("  2.5 "))), 2.5);
        assert_eq!(js_number(Some(&json!(""))), 0.0);
        assert_eq!(js_number(Some(&json!("0x10"))), 16.0);
        assert!(js_number(Some(&json!("abc"))).is_nan());
        assert!(js_number(Some(&json!("inf"))).is_nan());
        assert!(js_number(Some(&json!({}))).is_nan());
        assert_eq!(js_number(Some(&json!(["2"]))), 2.0);
    }

    #[test]
    fn number_to_string_matches_js() {
        assert_eq!(js_number_to_string(20.0), "20");
        assert_eq!(js_number_to_string(-5.0), "-5");
        assert_eq!(js_number_to_string(1.5), "1.5");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(0.0), "0");
        assert_eq!(js_number_to_string(f64::NAN), "NaN");
    }

    #[test]
    fn slicing_is_utf16_based() {
        assert_eq!(slice_utf16("abcdef", 3), "abc");
        assert_eq!(slice_utf16("中文字", 2), "中文");
        assert_eq!(slice_utf16_from("abcdef", 2), "cdef");
        assert_eq!(slice_utf16_range("abcdef", 1, 3), "bc");
        assert_eq!(trim_end_js("a \n\t"), "a");
        assert_eq!(collapse_js_space("  a \n b  "), "a b");
    }
}
