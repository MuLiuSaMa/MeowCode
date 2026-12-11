//! 与 JavaScript 语义对齐的数值 / 字符串 / JSON 工具。
//!
//! 这些函数存在的唯一理由是「结果要和 Node 端逐字节一样」。Rust 标准库在边界上的语义
//! 与 JS 不同——`serde_json` 的数字输出是 ryu 的格式（`1e21` 而不是 `1e+21`）、
//! `f64::max` 遇到 NaN 会挑另一个而不是返回 NaN、`f64::trunc` 之外没有
//! `ToIntegerOrInfinity`——差一位小数或一个分组符，契约测试就会红。
//!
//! 已知不对齐、且刻意不处理的地方：
//! - `to_number` 对数组 / 对象一律给 NaN（JS 走 ToPrimitive：`[]` → 0、`[5]` → 5）。
//!   上下文估算的入参里不会出现这两种形状。
//! - `to_locale_string` 固定按 en-US / zh-CN 的分组（千分位逗号、最多 3 位小数、
//!   half-expand）。Node 的 `toLocaleString()` 用 ICU 默认 locale，换成 de-DE 之类
//!   分组符不同的 locale 就会分叉；契约 fixture 里记了录制时的 locale。
//! - 孤立代理（lone surrogate）在 Rust 里无法表示，`stringify` 不会输出 `\udXXX`。

use serde_json::{Map, Value};

/// `String.prototype.length`：UTF-16 码元数。复用 `meow-store` 的同一实现，
/// 免得两处各写一遍再各错一遍。
pub fn utf16_len(text: &str) -> usize {
    meow_store::js::utf16_len(text)
}

/// `String.prototype.trim`（JS 的 `\s` 比 Rust 的 `char::is_whitespace` 多 U+FEFF）。
pub fn trim_js(text: &str) -> &str {
    meow_store::js::trim_js(text)
}

/// 最短可往返的十进制数字串 + 指数 `n`（满足 `值 = digits × 10^(n - k)`，`k` 为位数）。
///
/// Rust 的 `{:e}` 与 V8 一样输出「能唯一还原该 double 的最短数字串」，
/// 所以只要按 ECMA-262 的 NumberToString 规则重新排版，就与 JS 逐字节一致。
fn shortest_digits(value: f64) -> (String, i32) {
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("Rust 的 {:e} 一定带指数段");
    let exponent: i32 = exponent.parse().expect("指数段一定是整数");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    (digits, exponent + 1)
}

/// `Number.prototype.toString`（ECMA-262 NumberToString）。
pub fn number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    // +0 与 -0 都写成 "0"（JS 用 ToString 而非 Intl）。
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }

    let negative = value < 0.0;
    let (digits, n) = shortest_digits(value.abs());
    let k = digits.len() as i32;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        // 整数：补零到 n 位。
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        // 小数点落在数字串内部。
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        // 0.000ddd 形式；n ≤ -6 才改用指数。
        out.push_str("0.");
        for _ in 0..-n {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        // 指数形式：1e+21 / 1.5e-7。
        let exponent = n - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent >= 0 { '+' } else { '-' });
        out.push_str(&exponent.abs().to_string());
    }
    out
}

/// `JSON.stringify` 对数字的输出：NaN / ±Infinity 没有 JSON 表示，落成 `null`。
pub fn number_to_json(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    number_to_string(value)
}

/// 与 `JSON.stringify` 等价的紧凑序列化（不含缩进）。
///
/// 数字一律先落成 double 再按 `Number::toString` 输出：JS 没有整数类型，
/// 超出 2^53 的整数字面量经 `JSON.parse` 之后本来就只剩 double 的精度。
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            out.push_str(&number_to_json(number.as_f64().unwrap_or(f64::NAN)));
        }
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(item, out);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify` 的字符串转义：只转义 `"` `\` 与 U+0020 以下（`\b \t \n \f \r`
/// 有短写，其余走 `\u00xx` 小写十六进制）；非 ASCII 一律原样输出。
fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{9}' => out.push_str("\\t"),
            '\u{A}' => out.push_str("\\n"),
            '\u{C}' => out.push_str("\\f"),
            '\u{D}' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// JS 的 `ToNumber`（字符串走 StringNumericLiteral；数组 / 对象按 NaN 处理，见模块文档）。
pub fn to_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(true) => 1.0,
        Value::Bool(false) => 0.0,
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => string_to_number(text),
        Value::Array(_) | Value::Object(_) => f64::NAN,
    }
}

/// 字符串 → 数字：只接受 JS 的 StringNumericLiteral。
///
/// 不能直接用 `str::parse::<f64>()`——它会额外吃下 `inf` / `nan` / `1_000`，
/// 而 JS 对这几种写法返回 NaN（`"Infinity"` 才是 Infinity）。
fn string_to_number(text: &str) -> f64 {
    let trimmed = trim_js(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let (sign, rest) = match trimmed.as_bytes().first() {
        Some(b'+') => (1.0, &trimmed[1..]),
        Some(b'-') => (-1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    if rest == "Infinity" {
        return sign * f64::INFINITY;
    }
    for (prefix, radix) in [("0x", 16u32), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = rest.strip_prefix(prefix) {
            // 进制前缀必须小写（JS 的 "0X10" 是 NaN），且只接受无符号整数字面量。
            return u64::from_str_radix(digits, radix)
                .map(|parsed| sign * parsed as f64)
                .unwrap_or(f64::NAN);
        }
    }
    if !is_decimal_literal(rest) {
        return f64::NAN;
    }
    sign * rest.parse::<f64>().unwrap_or(f64::NAN)
}

/// `[0-9]*\.?[0-9]+([eE][+-]?[0-9]+)?` 或 `[0-9]+\.` 形态；其余一律 NaN。
fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut integer_digits = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
        integer_digits += 1;
    }
    let mut fraction_digits = 0;
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            fraction_digits += 1;
        }
    }
    if integer_digits == 0 && fraction_digits == 0 {
        return false;
    }
    if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
        index += 1;
        if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
            index += 1;
        }
        let mut exponent_digits = 0;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            exponent_digits += 1;
        }
        if exponent_digits == 0 {
            return false;
        }
    }
    index == bytes.len()
}

/// JS 的 `ToBoolean`。
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => {
            let number = number.as_f64().unwrap_or(f64::NAN);
            !number.is_nan() && number != 0.0
        }
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS 的 `ToIntegerOrInfinity`：NaN → 0，其余向零取整，±Infinity 保留。
pub fn to_integer_or_infinity(value: f64) -> f64 {
    if value.is_nan() {
        return 0.0;
    }
    if value.is_infinite() {
        return value;
    }
    value.trunc()
}

/// `Array.prototype.slice(start, end)` 的下标区间（已夹到 `[0, len]`）。
///
/// 负下标从末尾数起、`null` 当 0、缺省 `end` 取 len —— `breakdownMessages` 的
/// `topTools` 与 `estimateRequestInputTokens` 的 `messageCount` 都直接走这条语义，
/// 负数 / 小数下标照抄才不会出现「Rust 版多留一条」这种偏差。
pub fn slice_bounds(len: usize, start: f64, end: Option<f64>) -> (usize, usize) {
    let len_f = len as f64;
    let start = to_integer_or_infinity(start);
    let from = if start < 0.0 {
        (len_f + start).max(0.0)
    } else {
        start.min(len_f)
    };
    let to = match end {
        None => len_f,
        Some(end) => {
            let end = to_integer_or_infinity(end);
            if end < 0.0 {
                (len_f + end).max(0.0)
            } else {
                end.min(len_f)
            }
        }
    };
    let from = from as usize;
    let to = to as usize;
    if to <= from { (from, from) } else { (from, to) }
}

/// `Math.max`：任一侧是 NaN 就返回 NaN（Rust 的 `f64::max` 会忽略 NaN）。
pub fn max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if a == b {
        // 相等时 +0 胜出（Math.max(-0, +0) === +0）。
        return if a.is_sign_negative() { b } else { a };
    }
    if a > b { a } else { b }
}

/// `Math.min`：任一侧是 NaN 就返回 NaN；相等时 -0 胜出。
pub fn min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if a == b {
        return if a.is_sign_positive() { b } else { a };
    }
    if a < b { a } else { b }
}

/// `Number.prototype.toLocaleString()`（en-US / zh-CN 口径：千分位逗号、最多 3 位小数、
/// 按十进制串 half-expand 进位、去掉小数末尾的 0）。
///
/// 舍入对象是「最短十进制数字串」而不是 double 的精确二进制值：`1.0005` 在二进制里
/// 略小于 1.0005，ICU 仍然给 `1.001`，照抄这条才与 Node 一致。
pub fn to_locale_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-∞" } else { "∞" }.to_owned();
    }

    let negative = value.is_sign_negative();
    let (digits, n) = shortest_digits(value.abs());
    let k = digits.len() as i32;

    // 展开成「整数位 ++ 小数位」，point 是小数点位置。
    let mut all: Vec<u8> = Vec::new();
    let mut point: usize;
    if n >= k {
        all.extend_from_slice(digits.as_bytes());
        all.extend(std::iter::repeat_n(b'0', (n - k) as usize));
        point = all.len();
    } else if n > 0 {
        all.extend_from_slice(digits.as_bytes());
        point = n as usize;
    } else {
        all.push(b'0');
        all.extend(std::iter::repeat_n(b'0', (-n) as usize));
        all.extend_from_slice(digits.as_bytes());
        point = 1;
    }

    const MAX_FRACTION_DIGITS: usize = 3;
    if all.len() > point + MAX_FRACTION_DIGITS {
        let dropped = all[point + MAX_FRACTION_DIGITS];
        all.truncate(point + MAX_FRACTION_DIGITS);
        if dropped >= b'5' {
            let mut index = all.len();
            loop {
                if index == 0 {
                    // 进位穿过了最高位：整体左移一位。
                    all.insert(0, b'1');
                    point += 1;
                    break;
                }
                index -= 1;
                if all[index] == b'9' {
                    all[index] = b'0';
                } else {
                    all[index] += 1;
                    break;
                }
            }
        }
    }

    // minimumFractionDigits = 0：小数末尾的 0 全部去掉。
    let mut end = all.len();
    while end > point && all[end - 1] == b'0' {
        end -= 1;
    }

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&group_thousands(&all[..point]));
    if end > point {
        out.push('.');
        out.push_str(&String::from_utf8_lossy(&all[point..end]));
    }
    out
}

fn group_thousands(digits: &[u8]) -> String {
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, byte) in digits.iter().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(*byte as char);
    }
    out
}

/// 把 f64 放进 JSON 树：NaN / ±Infinity 没有 JSON 表示，与 `JSON.stringify` 一样落成 `null`。
pub fn number_value(value: f64) -> Value {
    match serde_json::Number::from_f64(value) {
        Some(number) => Value::Number(number),
        None => Value::Null,
    }
}

/// 按给定顺序构造对象（`serde_json` 的 `preserve_order` 保证输出键序与插入序一致）。
pub fn object(entries: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (key, value) in entries {
        map.insert(key.to_owned(), value);
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_to_string_matches_javascript() {
        assert_eq!(number_to_string(0.0), "0");
        assert_eq!(number_to_string(-0.0), "0");
        assert_eq!(number_to_string(1.0), "1");
        assert_eq!(number_to_string(170_000.0), "170000");
        assert_eq!(number_to_string(0.1), "0.1");
        assert_eq!(number_to_string(1.0 / 3.0), "0.3333333333333333");
        assert_eq!(number_to_string(1234.5), "1234.5");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1e-7), "1e-7");
        assert_eq!(number_to_string(1e-6), "0.000001");
        assert_eq!(
            number_to_string(12_345_678_901_234_567_890.0),
            "12345678901234567000"
        );
        assert_eq!(number_to_string(f64::NAN), "NaN");
        assert_eq!(number_to_string(f64::INFINITY), "Infinity");
        assert_eq!(number_to_string(f64::NEG_INFINITY), "-Infinity");
    }

    #[test]
    fn number_to_json_turns_non_finite_into_null() {
        assert_eq!(number_to_json(f64::NAN), "null");
        assert_eq!(number_to_json(f64::INFINITY), "null");
        assert_eq!(number_to_json(f64::NEG_INFINITY), "null");
        assert_eq!(number_to_json(-0.0), "0");
        assert_eq!(number_to_json(1e21), "1e+21");
    }

    #[test]
    fn stringify_matches_json_stringify() {
        let value: Value = serde_json::from_str(r#"{"a":1,"b":[true,null,"x"]}"#).unwrap();
        assert_eq!(stringify(&value), r#"{"a":1,"b":[true,null,"x"]}"#);

        let tricky: Value =
            serde_json::from_str(r#"{"q":"a\"b","c":"\u0001\n","e":"😀","n":1e21}"#).unwrap();
        assert_eq!(
            stringify(&tricky),
            "{\"q\":\"a\\\"b\",\"c\":\"\\u0001\\n\",\"e\":\"😀\",\"n\":1e+21}"
        );
    }

    #[test]
    fn to_number_follows_string_numeric_literal() {
        assert_eq!(to_number(&Value::Null), 0.0);
        assert_eq!(to_number(&Value::from(3)), 3.0);
        assert_eq!(to_number(&Value::from("3")), 3.0);
        assert_eq!(to_number(&Value::from("  3.5 ")), 3.5);
        assert_eq!(to_number(&Value::from("")), 0.0);
        assert_eq!(to_number(&Value::from("0x10")), 16.0);
        assert_eq!(to_number(&Value::from("Infinity")), f64::INFINITY);
        assert!(to_number(&Value::from("inf")).is_nan());
        assert!(to_number(&Value::from("1_000")).is_nan());
        assert!(to_number(&Value::from("abc")).is_nan());
        assert!(to_number(&Value::from("1e")).is_nan());
        assert_eq!(to_number(&Value::from("1e3")), 1000.0);
        assert_eq!(to_number(&Value::from(".5")), 0.5);
        assert!(to_number(&Value::Array(vec![Value::from(1)])).is_nan());
    }

    #[test]
    fn truthy_matches_to_boolean() {
        assert!(!truthy(&Value::Null));
        assert!(!truthy(&Value::from(0)));
        assert!(!truthy(&Value::from("")));
        assert!(!truthy(&Value::Bool(false)));
        assert!(truthy(&Value::from("0")));
        assert!(truthy(&Value::Array(Vec::new())));
        assert!(truthy(&Value::from(1)));
    }

    #[test]
    fn slice_bounds_follow_array_slice() {
        assert_eq!(slice_bounds(5, 0.0, None), (0, 5));
        assert_eq!(slice_bounds(5, 2.0, None), (2, 5));
        assert_eq!(slice_bounds(5, -1.0, None), (4, 5));
        assert_eq!(slice_bounds(5, 0.0, Some(0.0)), (0, 0));
        assert_eq!(slice_bounds(5, 0.0, Some(-1.0)), (0, 4));
        assert_eq!(slice_bounds(5, 1.7, None), (1, 5));
        assert_eq!(slice_bounds(5, 99.0, None), (5, 5));
        assert_eq!(slice_bounds(5, f64::NAN, None), (0, 5));
        assert_eq!(slice_bounds(0, 0.0, None), (0, 0));
    }

    #[test]
    fn max_and_min_propagate_nan() {
        assert!(max(0.0, f64::NAN).is_nan());
        assert!(min(f64::NAN, 1.0).is_nan());
        assert_eq!(max(4000.0, 5000.0), 5000.0);
        assert_eq!(min(4000.0, 5000.0), 4000.0);
        assert!(max(-0.0, 0.0).is_sign_positive());
        assert!(min(-0.0, 0.0).is_sign_negative());
    }

    #[test]
    fn to_locale_string_matches_intl_defaults() {
        assert_eq!(to_locale_string(250_000.0), "250,000");
        assert_eq!(to_locale_string(1_234_567.0), "1,234,567");
        assert_eq!(to_locale_string(1.0), "1");
        assert_eq!(to_locale_string(0.0), "0");
        assert_eq!(to_locale_string(-0.0), "-0");
        assert_eq!(to_locale_string(1234.5678), "1,234.568");
        assert_eq!(to_locale_string(1.0005), "1.001");
        assert_eq!(to_locale_string(1.00049), "1");
        assert_eq!(to_locale_string(0.0005), "0.001");
        assert_eq!(to_locale_string(0.00049), "0");
        assert_eq!(to_locale_string(999.9995), "1,000");
        assert_eq!(to_locale_string(1_234_567.891), "1,234,567.891");
        assert_eq!(to_locale_string(1.5), "1.5");
        assert_eq!(to_locale_string(1e-7), "0");
        assert_eq!(to_locale_string(1e21), "1,000,000,000,000,000,000,000");
        assert_eq!(to_locale_string(f64::NAN), "NaN");
        assert_eq!(to_locale_string(f64::INFINITY), "∞");
        assert_eq!(to_locale_string(f64::NEG_INFINITY), "-∞");
    }
}
