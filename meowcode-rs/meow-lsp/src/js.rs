//! 与 JavaScript 语义对齐的小工具。
//!
//! 存在的唯一理由是「结果要和 Node 端逐字节一样」：Rust 标准库在数字写法（`1.0` vs `1`、
//! `1e21` vs `1e+21`）、字符串长度（UTF-8 字节 vs UTF-16 码元）、空白字符集（White_Space
//! vs `\s`）上都不一样，差一处契约测试就红。
//!
//! 刻意不对齐的地方（Node 行为无法在 Rust 的 `String` 里表达）：
//! - 截断点落在代理对中间时 Node 会留下孤立代理，`JSON.stringify` 写成 `\udXXX`；这里整字符
//!   少取一个码元（`utf16_prefix` / `utf16_suffix`）。

use serde_json::{Number, Value};

/// JS `\s` 的字符集：比 Rust 的 `char::is_whitespace` 多 U+FEFF、少 U+0085。
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim`。
pub fn trim_js(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// JS 的 `String.prototype.length`：UTF-16 码元数。
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// `text.slice(0, units)`：取前 `units` 个 UTF-16 码元（整字符，不拆代理对）。
pub fn utf16_prefix(text: &str, units: usize) -> String {
    let mut used = 0usize;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let next = used + c.len_utf16();
        if next > units {
            break;
        }
        out.push(c);
        used = next;
    }
    out
}

/// `text.slice(-units)`：取后 `units` 个 UTF-16 码元（整字符）。
pub fn utf16_suffix(text: &str, units: usize) -> String {
    let total = utf16_len(text);
    if total <= units {
        return text.to_owned();
    }
    let skip = total - units;
    let mut used = 0usize;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if used >= skip {
            out.push(c);
        }
        used += c.len_utf16();
    }
    out
}

/// `.replace(/\s+/g, " ")`。
pub fn collapse_js_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if is_js_space(c) {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

/// ECMAScript `Number::toString`（JSON.stringify 用的同一套写法）。
///
/// Rust 的 `{}` 与 serde_json/ryu 都会写出 `1.0` / `1e21`，Node 写的是 `1` / `1e+21`；
/// 分帧与 JSON-RPC 报文是逐字节契约，必须走这一套。
pub fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    // -0 与 0 在 JS 里都写成 "0"。
    if value == 0.0 {
        return "0".to_owned();
    }
    let negative = value < 0.0;
    // `{:e}` 给的是最短可往返的数字串（与 V8 的最短表示同源），再按规范重新排版。
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("Rust 的 {:e} 一定带指数部分");
    let exponent: i32 = exponent.parse().expect("{:e} 的指数一定是整数");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    // value = 0.digits × 10^n
    let n = exponent + 1;

    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign = if e >= 0 { "+" } else { "-" };
        let mantissa = if k == 1 {
            digits.clone()
        } else {
            format!("{}.{}", &digits[..1], &digits[1..])
        };
        format!("{mantissa}e{sign}{}", e.abs())
    };

    if negative { format!("-{body}") } else { body }
}

/// JSON.stringify 的数字节点：整数值写成整数（Node 没有 `1.0` 这种写法）。
pub fn js_number_value(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        if value >= 0.0 {
            return Value::Number(Number::from(value as u64));
        }
        return Value::Number(Number::from(value as i64));
    }
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// `JSON.parse` 的数字语义：所有数字都是 f64，超出 ±2^53 的整数会丢精度。
///
/// serde_json 会把能放进 u64/i64 的整数原样保留，直接回写就比 Node 多出几位有效数字，
/// 所以解析外部 JSON（分帧的 body、lsp.json）之后统一走一遍。
pub fn normalize_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            const MAX_SAFE: u64 = 9_007_199_254_740_992;
            if let Some(unsigned) = number.as_u64() {
                if unsigned > MAX_SAFE {
                    *value = js_number_value(unsigned as f64);
                }
            } else if let Some(signed) = number.as_i64() {
                if signed.unsigned_abs() > MAX_SAFE {
                    *value = js_number_value(signed as f64);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_numbers),
        Value::Object(map) => map.iter_mut().for_each(|(_, item)| normalize_numbers(item)),
        _ => {}
    }
}

/// `String(value)`：诊断里 `String(item.message ?? "")` / `String(item.code)` 走这条。
pub fn js_string_of(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                i.to_string()
            } else if let Some(u) = number.as_u64() {
                u.to_string()
            } else if let Some(f) = number.as_f64() {
                js_number_to_string(f)
            } else {
                String::new()
            }
        }
        Value::String(text) => text.clone(),
        // Array.prototype.join：null / undefined 落成空串。
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string_of(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `JSON.stringify(value)`：键序按插入顺序（serde_json 已开 `preserve_order`）。
pub fn to_node_json_string(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = number.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = number.as_f64() {
                // JSON.stringify 把 NaN / Infinity 写成 null。
                if f.is_finite() {
                    out.push_str(&js_number_to_string(f));
                } else {
                    out.push_str("null");
                }
            } else {
                out.push_str("null");
            }
        }
        Value::String(text) => write_json_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json_string(key, out);
                out.push(':');
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_json_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // V8 用小写十六进制写 \uXXXX。
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_are_written_like_javascript() {
        assert_eq!(js_number_to_string(1.0), "1");
        assert_eq!(js_number_to_string(-0.0), "0");
        assert_eq!(js_number_to_string(1.5), "1.5");
        assert_eq!(js_number_to_string(0.1), "0.1");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(1e-7), "1e-7");
        assert_eq!(js_number_to_string(1e-6), "0.000001");
        assert_eq!(js_number_to_string(100.0), "100");
        assert_eq!(js_number_to_string(-2.5), "-2.5");
    }

    #[test]
    fn json_stringify_keeps_key_order_and_number_shape() {
        let value = json!({ "b": 1, "a": 1.0, "c": [1, 2] });
        assert_eq!(to_node_json_string(&value), r#"{"b":1,"a":1,"c":[1,2]}"#);
        assert_eq!(
            to_node_json_string(&json!("a\"b\\c\n\u{1}")),
            r#""a\"b\\c\n\u0001""#
        );
    }

    #[test]
    fn utf16_helpers_count_code_units() {
        assert_eq!(utf16_len("a😀b"), 4);
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
        assert_eq!(utf16_suffix("ab😀", 2), "😀");
    }

    #[test]
    fn js_string_of_matches_string_coercion() {
        assert_eq!(js_string_of(&json!(null)), "null");
        assert_eq!(js_string_of(&json!([1, null, "x"])), "1,,x");
        assert_eq!(js_string_of(&json!({ "a": 1 })), "[object Object]");
        assert_eq!(js_string_of(&json!(2322)), "2322");
    }
}
