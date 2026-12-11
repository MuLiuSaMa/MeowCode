//! `JSON.stringify(value, null, 2)` 与 JS 数字 / 字符串的边界语义。
//!
//! 紧凑写盘（journal / outcomes 的一行一条）直接用 [`JsValue::stringify`]；
//! 但 `profile.json` / `guidelines.json` / `ledger.json` / `state.json` 是
//! `JSON.stringify(value, null, 2)`，而 `meow-session::json` 只提供紧凑形式。
//! 这里补一个 pretty 版本，规则与紧凑版逐条一致：
//!
//! - 键序 = 插入序；对象里 `undefined` 值的键整键消失；
//! - 数组里的 `undefined` 写 `null`；非有限数字写 `null`；
//! - 字符串按 UTF-16 码元转义，孤立代理写 `\udxxx`（小写十六进制），U+2028 / U+2029 不转义；
//! - 空对象 / 空数组写 `{}` / `[]`，不换行。
//!
//! 另外提供 `String(number)`（模板字符串里 `${revision}`）与 `Number(string)`
//! （frontmatter 里 `Number(meta.revision ?? "1")`）两个 JS 语义。

use meow_session::json::{JsString, JsValue, format_js_number};
use meow_store::js::{trim_js, utf16_len};

/// `JSON.stringify(value, null, 2)`；顶层 `undefined` 返回 `None`。
pub fn stringify_pretty(value: &JsValue) -> Option<String> {
    let mut out = String::new();
    write_value(&mut out, value, Some(2), 0).then_some(out)
}

/// `String(number)`：模板字符串里的数字写法。非有限值不是 JSON 的 `null`。
pub fn number_text(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    format_js_number(value)
}

/// `Number(text)`（ECMA-262 `StringNumericLiteral` 的常用子集）。
///
/// frontmatter 的 `revision` / `evidence` 可能是任何手写值：`"3"`、`"0x10"`、`"abc"`、`""`。
/// 与 JS 一样：空串（含纯空白）是 `0`，十六 / 二 / 八进制不接受符号，其余不合法一律 `NaN`。
pub fn number_from_text(text: &str) -> f64 {
    let text = trim_js(text);
    if text.is_empty() {
        return 0.0;
    }
    if text == "Infinity" {
        return f64::INFINITY;
    }
    if text == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    if let Some(rest) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return radix_digits(rest, 16);
    }
    if let Some(rest) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
        return radix_digits(rest, 2);
    }
    if let Some(rest) = text.strip_prefix("0o").or_else(|| text.strip_prefix("0O")) {
        return radix_digits(rest, 8);
    }
    let unsigned = text
        .strip_prefix('+')
        .or_else(|| text.strip_prefix('-'))
        .unwrap_or(text);
    if unsigned == "Infinity" {
        // "+Infinity" / "-Infinity" 已在上面处理；这里只可能是 `+Infinity` 被剥掉符号前漏判
        return if text.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if !is_decimal_literal(unsigned) {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

fn radix_digits(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    let mut value = 0.0f64;
    for character in digits.chars() {
        let Some(digit) = character.to_digit(radix) else {
            return f64::NAN;
        };
        value = value * f64::from(radix) + f64::from(digit);
    }
    value
}

/// `DecimalDigits . DecimalDigits? ExponentPart?` / `. DecimalDigits ExponentPart?`。
fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    let mut digits = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
        digits += 1;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        index += 1;
        if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
            index += 1;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == start {
            return false;
        }
    }
    index == bytes.len()
}

/// JS 字符串的 UTF-16 码元长度。
pub fn js_length(text: &str) -> usize {
    utf16_len(text)
}

/// `Number(value)`（只覆盖学习产物会出现的形状）。
pub fn js_to_number(value: &JsValue) -> f64 {
    match value {
        JsValue::Number(number) => *number,
        JsValue::Bool(flag) => f64::from(u8::from(*flag)),
        JsValue::Null => 0.0,
        JsValue::String(text) => number_from_text(&text.to_string_lossy()),
        JsValue::Array(_) => number_from_text(&js_to_string(value)),
        JsValue::Undefined | JsValue::Object(_) => f64::NAN,
    }
}

/// 模板字符串 / `String(value)` 的 ToString（数组按 `join(",")`，对象是 `[object Object]`）。
pub fn js_to_string(value: &JsValue) -> String {
    match value {
        JsValue::Undefined => "undefined".to_owned(),
        JsValue::Null => "null".to_owned(),
        JsValue::Bool(flag) => flag.to_string(),
        JsValue::Number(number) => number_text(*number),
        JsValue::String(text) => text.to_string_lossy(),
        JsValue::Array(items) => items
            .iter()
            .map(|item| match item {
                JsValue::Undefined | JsValue::Null => String::new(),
                other => js_to_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        JsValue::Object(_) => "[object Object]".to_owned(),
    }
}

fn write_newline_indent(out: &mut String, indent: Option<usize>, depth: usize) {
    let Some(width) = indent else { return };
    out.push('\n');
    for _ in 0..width * depth {
        out.push(' ');
    }
}

fn write_value(out: &mut String, value: &JsValue, indent: Option<usize>, depth: usize) -> bool {
    match value {
        JsValue::Undefined => {
            if depth == 0 {
                return false;
            }
            out.push_str("null");
        }
        JsValue::Null => out.push_str("null"),
        JsValue::Bool(true) => out.push_str("true"),
        JsValue::Bool(false) => out.push_str("false"),
        JsValue::Number(number) => out.push_str(&format_js_number(*number)),
        JsValue::String(text) => write_string(out, text.units()),
        JsValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return true;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_newline_indent(out, indent, depth + 1);
                if matches!(item, JsValue::Undefined) {
                    out.push_str("null");
                } else {
                    write_value(out, item, indent, depth + 1);
                }
            }
            write_newline_indent(out, indent, depth);
            out.push(']');
        }
        JsValue::Object(object) => {
            let entries: Vec<_> = object
                .iter()
                .filter(|(_, item)| !matches!(item, JsValue::Undefined))
                .collect();
            if entries.is_empty() {
                out.push_str("{}");
                return true;
            }
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_newline_indent(out, indent, depth + 1);
                write_string(out, &key.encode_utf16().collect::<Vec<u16>>());
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write_value(out, item, indent, depth + 1);
            }
            write_newline_indent(out, indent, depth);
            out.push('}');
        }
    }
    true
}

/// `JSON.stringify` 的字符串字面量（与 `meow-session::json` 的转义集一致）。
fn write_string(out: &mut String, units: &[u16]) {
    out.push('"');
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        match unit {
            0x22 => out.push_str("\\\""),
            0x5C => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            0x0A => out.push_str("\\n"),
            0x0D => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x00..=0x1F => out.push_str(&format!("\\u{unit:04x}")),
            0xD800..=0xDBFF => {
                let paired = units.get(index + 1).copied();
                match paired {
                    Some(low @ 0xDC00..=0xDFFF) => {
                        let code = 0x10000
                            + (u32::from(unit) - 0xD800) * 0x400
                            + (u32::from(low) - 0xDC00);
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        index += 2;
                        continue;
                    }
                    _ => out.push_str(&format!("\\u{unit:04x}")),
                }
            }
            0xDC00..=0xDFFF => out.push_str(&format!("\\u{unit:04x}")),
            _ => out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}')),
        }
        index += 1;
    }
    out.push('"');
}

/// 把 [`JsString`] 写进 UTF-8 文本文件：孤立代理按 Node 的 UTF-8 编码器变成 U+FFFD。
pub fn js_string_to_text(text: &JsString) -> String {
    text.to_string_lossy()
}
