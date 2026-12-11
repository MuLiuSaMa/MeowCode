//! 与 JavaScript 语义对齐的数值 / 字符串小工具。
//!
//! 这里的每个函数都对应 Node 侧一个具体写法，存在的唯一理由是「输出要和 Node 逐字节一样」：
//! Rust 标准库在边界上语义不同——`{:.1}` 是四舍六入五成双（`0.25` → `"0.2"`），
//! 而 JS 的 `toFixed` 在恰好一半时取较大的那个（`0.25` → `"0.3"`）；`f64::max` 遇到 NaN
//! 会返回另一个操作数，而 `Math.max` 传染 NaN。视频时间戳、体积文案、ffmpeg 采样率都直接
//! 经过这些格式化，差一位小数就会写进给模型的文本里。

use serde_json::Value;

pub use meow_context::js::{number_to_string, trim_js, utf16_len};

/// `Math.max`：任一操作数是 NaN 就回 NaN（Rust 的 `f64::max` 会挑另一个）。
pub fn math_max(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        return f64::NAN;
    }
    if left > right { left } else { right }
}

/// `Math.min`：同上。
pub fn math_min(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        return f64::NAN;
    }
    if left < right { left } else { right }
}

/// `Math.round`：一半向 +∞ 取整（`Math.round(-2.5) === -2`）。
pub fn math_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `String.prototype.padStart`：按 UTF-16 码元计长度，够长就不动。
pub fn pad_start(text: &str, target_len: usize, pad: char) -> String {
    let current = utf16_len(text);
    if current >= target_len {
        return text.to_owned();
    }
    let mut out = String::new();
    for _ in 0..(target_len - current) {
        out.push(pad);
    }
    out.push_str(text);
    out
}

/// `Number.prototype.toFixed`。
///
/// 规范是「取让 `n / 10^f - x` 最接近 0 的整数 `n`，并列时取较大的 `n`」——也就是**精确值上的
/// 四舍五入**，而不是二进制舍入。Rust 的 `{:.N}` 是 round-half-to-even，所以这里先把值按
/// 足够长的十进制展开打印出来（Rust 的浮点格式化是正确舍入的，`f + 40` 位足以覆盖
/// double 在本crate 用到的量级上的精确展开），再在十进制串上做「≥5 进位」。
///
/// 负数在恰好一半时取较大的 `n`（朝 +∞），所以 `-0.25` 是 `"-0.2"` 而不是 `"-0.3"`。
pub fn to_fixed(value: f64, digits: usize) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    // |x| ≥ 1e21 时 JS 直接回 Number::toString（toFixed 不产生指数记法）。
    if value.abs() >= 1e21 {
        return number_to_string(value);
    }

    let negative = value < 0.0;
    let magnitude = value.abs();
    let extra = 40;
    let printed = format!("{:.*}", digits + extra, magnitude);
    let (integer_part, fraction_part) = printed.split_once('.').unwrap_or((&printed, ""));

    let fraction: Vec<u8> = fraction_part.as_bytes().to_vec();
    let mut kept: Vec<u8> = fraction.iter().take(digits).copied().collect();
    while kept.len() < digits {
        kept.push(b'0');
    }
    let rest = &fraction[digits.min(fraction.len())..];

    // 「余下的第一位 ≥ 5」就进位：并列与超过一半在 JS 里都取较大的 n。
    let round_up = match rest.first() {
        Some(digit) => {
            if *digit > b'5' {
                true
            } else if *digit < b'5' {
                false
            } else {
                // 恰好 5：负数要朝 +∞，即绝对值不进位；其余一律进位。
                let exact_half = rest[1..].iter().all(|byte| *byte == b'0');
                !(negative && exact_half)
            }
        }
        None => false,
    };

    let mut all: Vec<u8> = integer_part.as_bytes().to_vec();
    all.extend_from_slice(&kept);
    if round_up {
        let mut index = all.len();
        loop {
            if index == 0 {
                all.insert(0, b'1');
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

    let split = all.len() - digits;
    let integer_text = String::from_utf8_lossy(&all[..split]).into_owned();
    let fraction_text = String::from_utf8_lossy(&all[split..]).into_owned();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&integer_text);
    if digits > 0 {
        out.push('.');
        out.push_str(&fraction_text);
    }
    out
}

/// `String → Number`（ECMA-262 StringToNumber）。
///
/// 空串与纯空白是 0；`Infinity` / `0x` / `0o` / `0b` 前缀按 JS 解析；其余走十进制。
/// Rust 的 `f64::from_str` 会接受 `inf` / `nan` / `infinity`，与 JS 不同，所以先自己判形。
pub fn string_to_number(text: &str) -> f64 {
    let trimmed = trim_js(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let (sign, body) = match trimmed.as_bytes().first() {
        Some(b'+') => (1.0, &trimmed[1..]),
        Some(b'-') => (-1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    if let Some(rest) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        return radix_number(rest, 16)
            .map(|value| sign * value)
            .unwrap_or(f64::NAN);
    }
    if let Some(rest) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        return radix_number(rest, 8)
            .map(|value| sign * value)
            .unwrap_or(f64::NAN);
    }
    if let Some(rest) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
        return radix_number(rest, 2)
            .map(|value| sign * value)
            .unwrap_or(f64::NAN);
    }
    if !is_decimal_literal(body) {
        return f64::NAN;
    }
    body.parse::<f64>()
        .map(|value| sign * value)
        .unwrap_or(f64::NAN)
}

fn radix_number(digits: &str, radix: u32) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }
    let mut value = 0.0f64;
    for character in digits.chars() {
        let digit = character.to_digit(radix)?;
        value = value * f64::from(radix) + f64::from(digit);
    }
    Some(value)
}

/// 十进制字面量的形状：`(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?`，且必须全 ASCII。
fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut digits_before = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
        digits_before += 1;
    }
    let mut digits_after = 0;
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            digits_after += 1;
        }
    }
    if digits_before == 0 && digits_after == 0 {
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

/// `String(value)`：模板串里插值时 Node 走的就是它。
pub fn value_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Number(number) => number_to_string(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => value_to_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// JS 的真值判定（`if (value)`）。
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => {
            let numeric = number.as_f64().unwrap_or(f64::NAN);
            numeric != 0.0 && !numeric.is_nan()
        }
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `Number(json)`：`??` 挡掉 null / undefined 之后剩下的形状。
pub fn json_to_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(true) => 1.0,
        Value::Bool(false) => 0.0,
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => string_to_number(text),
        // 数组 / 对象要走 ToPrimitive（`[]` → 0、`[5]` → 5），本 crate 的入参里不会出现。
        Value::Array(_) | Value::Object(_) => f64::NAN,
    }
}

/// 把 JS 的 number 落成 `JSON.stringify` 会写出的那个 JSON 值。
///
/// `serde_json` 对 f64 一律写 `31978.0` / `0.0`，而 JS 没有整数类型：`31978.0` 会被写成
/// `31978`、`0.0` 写成 `0`。整数值走 i64，其余走 f64；NaN / ±Infinity 没有 JSON 表示，落 `null`。
pub fn js_number(value: f64) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        return Value::Number(serde_json::Number::from(value as i64));
    }
    match serde_json::Number::from_f64(value) {
        Some(number) => Value::Number(number),
        None => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_matches_js_half_up() {
        // Node: (0.25).toFixed(1) === "0.3"，Rust 的 {:.1} 会给 "0.2"
        assert_eq!(to_fixed(0.25, 1), "0.3");
        assert_eq!(to_fixed(0.75, 1), "0.8");
        assert_eq!(to_fixed(1.25, 1), "1.3");
        assert_eq!(to_fixed(59.95, 1), "60.0");
        assert_eq!(to_fixed(0.05, 1), "0.1");
        assert_eq!(to_fixed(0.04, 1), "0.0");
        assert_eq!(to_fixed(0.0, 1), "0.0");
        assert_eq!(to_fixed(-0.25, 1), "-0.2");
        assert_eq!(to_fixed(0.7200000000000001, 6), "0.720000");
        assert_eq!(to_fixed(90.0, 6), "90.000000");
        // 9.95 的 double 精确值略小于 9.95，所以 JS 给的是 "9.9" 而不是 "10.0"
        assert_eq!(to_fixed(9.95, 1), "9.9");
        assert_eq!(to_fixed(9.96, 1), "10.0");
        assert_eq!(to_fixed(0.0, 0), "0");
        assert_eq!(to_fixed(f64::NAN, 1), "NaN");
        assert_eq!(to_fixed(f64::INFINITY, 1), "Infinity");
    }

    #[test]
    fn string_to_number_follows_js() {
        assert_eq!(string_to_number(""), 0.0);
        assert_eq!(string_to_number("   "), 0.0);
        assert_eq!(string_to_number("12.5"), 12.5);
        assert_eq!(string_to_number(" 12 "), 12.0);
        assert_eq!(string_to_number("1e3"), 1000.0);
        assert_eq!(string_to_number("0x10"), 16.0);
        assert!(string_to_number("N/A").is_nan());
        assert!(string_to_number("inf").is_nan());
        assert!(string_to_number("nan").is_nan());
        assert_eq!(string_to_number("Infinity"), f64::INFINITY);
        assert_eq!(string_to_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(string_to_number(".5"), 0.5);
        assert_eq!(string_to_number("5."), 5.0);
        assert!(string_to_number("1.2.3").is_nan());
    }

    #[test]
    fn math_helpers_propagate_nan() {
        assert!(math_max(f64::NAN, 1.0).is_nan());
        assert!(math_min(1.0, f64::NAN).is_nan());
        assert_eq!(math_max(0.0, -0.0), 0.0);
        assert_eq!(math_round(-2.5), -2.0);
        assert_eq!(math_round(2.5), 3.0);
    }

    #[test]
    fn pad_start_counts_utf16_units() {
        assert_eq!(pad_start("3.2", 4, '0'), "03.2");
        assert_eq!(pad_start("59.9", 4, '0'), "59.9");
        assert_eq!(pad_start("NaN", 4, '0'), "0NaN");
    }
}
