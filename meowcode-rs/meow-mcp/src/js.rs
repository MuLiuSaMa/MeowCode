//! JS 语义的小工具。
//!
//! MCP 这一层的可观测行为处处踩在 JS 的语义上，Rust 直接照搬会差几个字节：
//!
//! - `String.prototype.length` 是 **UTF-16 码元**数，不是字节数也不是码点数。`clipMcpText`
//!   的预算、首句硬切、字段描述上限全部按它算，CJK / emoji 输入下按 `chars().count()`
//!   或字节数算都会偏。
//! - `trim()` / `trimEnd()` 去的是 ECMAScript 的 WhiteSpace + LineTerminator，比
//!   `str::trim` 多一个 U+FEFF（ZWNBSP），少一个 U+0085。
//! - 模板串 `${value}` 走 `ToString`：对象是 `[object Object]`、数组是 `join(",")`、
//!   数字按 JS 的数字写法（`1` 不是 `1.0`）。
//! - `Array.prototype.sort()` 默认按 UTF-16 码元比较，和 Rust 的 UTF-8 字节序在
//!   U+E000 以上会分出不同的先后。
//!
//! 这些都放在一个模块里，方便对着 Node 逐条验。

use std::cmp::Ordering;

use serde_json::Value;

/// `String.prototype.length`：UTF-16 码元数。
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `String.prototype.slice(start, end)`（只支持 `start == 0` 的常见形态）。
///
/// `end` 为负时按 `length + end` 解释（`"abc".slice(0, -1) === "ab"`），超过长度时夹到长度。
///
/// 切点落在代理对中间时**回退到代理对起点**：`String` 存不了孤立代理，Node 在这种情况下
/// 产出的是半个代理（`JSON.stringify` 会写成 `\udXXX`），Rust 侧只能保住完整字符。
/// 这是与 Node 的已知偏差，契约用例刻意不覆盖「切点正好劈开 emoji」。
pub fn utf16_slice_from_zero(text: &str, end: isize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let length = units.len() as isize;
    let mut end = if end < 0 { length + end } else { end };
    if end > length {
        end = length;
    }
    if end <= 0 {
        return String::new();
    }
    let mut end = end as usize;
    // 切点不能落在低代理上：往前退一个码元
    if end < units.len() && (0xDC00..=0xDFFF).contains(&units[end]) {
        end -= 1;
    }
    String::from_utf16_lossy(&units[..end])
}

/// ECMAScript 的 WhiteSpace + LineTerminator（`trim` / `trimEnd` / 正则 `\s` 的并集）。
pub fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// 正则 `.` 不匹配的行终止符。
pub fn is_line_terminator(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `String.prototype.trim()`。
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// `String.prototype.trimEnd()`。
pub fn js_trim_end(text: &str) -> &str {
    text.trim_end_matches(is_js_whitespace)
}

/// `String.prototype.lastIndexOf(needle)`，返回 UTF-16 码元下标；找不到返回 -1。
pub fn utf16_last_index_of(text: &str, needle: &str) -> isize {
    let haystack: Vec<u16> = text.encode_utf16().collect();
    let pattern: Vec<u16> = needle.encode_utf16().collect();
    if pattern.is_empty() {
        return haystack.len() as isize;
    }
    if pattern.len() > haystack.len() {
        return -1;
    }
    let mut index = haystack.len() - pattern.len();
    loop {
        if haystack[index..index + pattern.len()] == pattern[..] {
            return index as isize;
        }
        if index == 0 {
            return -1;
        }
        index -= 1;
    }
}

/// JS 的数字写法（`String(number)`）。
///
/// 与 Rust 的 `{}` 差在三处：整数值不带 `.0`；`>= 1e21` 与 `< 1e-6` 走指数写法且指数带
/// 显式符号；`-0` 写成 `0`。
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
    if !(1e-6..1e21).contains(&magnitude) {
        // `format!("{:e}")` 给出最短往返的「尾数 e 指数」，指数无符号且不补零
        let raw = format!("{value:e}");
        return match raw.split_once('e') {
            Some((mantissa, exponent)) => {
                let exponent: i32 = exponent.parse().unwrap_or(0);
                let sign = if exponent < 0 { '-' } else { '+' };
                format!("{mantissa}e{sign}{}", exponent.abs())
            }
            None => raw,
        };
    }
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        // Rust 的 `{}` 就是最短往返十进制，和 V8 的 shortest 写法在常规区间一致
        format!("{value}")
    }
}

/// 模板串里的 `${value}`（`ToString`）。
pub fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Number(number) => number
            .as_f64()
            .map_or_else(|| number.to_string(), js_number_to_string),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                // `Array.prototype.join` 把 null / undefined 写成空串
                Value::Null => String::new(),
                other => js_to_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `${value ?? fallback}`：只有 null / undefined 才回落，其余按 `ToString` 渲染。
pub fn js_nullish_string(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_owned(),
        Some(other) => js_to_string(other),
    }
}

/// JS 的真值判定（`if (value)`）。
pub fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number
            .as_f64()
            .is_some_and(|value| value != 0.0 && !value.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `Array.prototype.sort()` 的默认比较：按 UTF-16 码元逐个比。
pub fn cmp_utf16(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// base64 字母表：标准 `+/` 与 URL-safe `-_` 都认（Node 的 `Buffer.from(s, "base64")` 两者通吃）。
fn base64_sextet(ch: char) -> Option<u8> {
    match ch {
        'A'..='Z' => Some(ch as u8 - b'A'),
        'a'..='z' => Some(ch as u8 - b'a' + 26),
        '0'..='9' => Some(ch as u8 - b'0' + 52),
        '+' | '-' => Some(62),
        '/' | '_' => Some(63),
        _ => None,
    }
}

/// `Buffer.from(text, "base64")`。
///
/// 实测口径（见 crate 文档的「base64」小节）：非法字符**跳过**而不是终止；遇到第一个 `=`
/// 就收尾（`"aGk=aGk="` 只有 2 字节）；不需要补齐；`-` / `_` 与 `+` / `/` 等价。
pub fn base64_decode(text: &str) -> Vec<u8> {
    let mut sextets: Vec<u8> = Vec::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '=' {
            break;
        }
        if let Some(value) = base64_sextet(ch) {
            sextets.push(value);
        }
    }
    let mut out = Vec::with_capacity(sextets.len() / 4 * 3 + 3);
    for chunk in sextets.chunks(4) {
        match chunk.len() {
            4 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
                out.push((chunk[2] << 6) | chunk[3]);
            }
            3 => {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
            }
            2 => out.push((chunk[0] << 2) | (chunk[1] >> 4)),
            _ => {}
        }
    }
    out
}

/// `atob()` 的合法性判定（SDK 的 `Base64Schema` 用它校验 image/audio 的 `data` 与 blob）。
///
/// WHATWG 的 forgiving-base64：先去掉 ASCII 空白，长度 mod 4 为 1 直接失败，再去掉末尾最多
/// 两个 `=`，剩下的必须全在字母表里。
pub fn is_valid_atob(text: &str) -> bool {
    let compact: String = text
        .chars()
        .filter(|ch| {
            !matches!(
                ch,
                '\u{0009}' | '\u{000A}' | '\u{000C}' | '\u{000D}' | '\u{0020}'
            )
        })
        .collect();
    if compact.len() % 4 == 1 {
        return false;
    }
    let trimmed = compact.trim_end_matches('=');
    // 末尾最多两个 `=`
    if compact.len() - trimmed.len() > 2 {
        return false;
    }
    trimmed.chars().all(|ch| base64_sextet(ch).is_some())
}

/// `z.number().int()`：`Number.isInteger` 的语义（`1.0` 也算整数）。
pub fn is_integer_number(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.is_finite() && number.fract() == 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn utf16_length_counts_code_units() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("中文"), 2);
        // emoji 是代理对：1 个字符、2 个码元
        assert_eq!(utf16_len("🐱"), 2);
    }

    #[test]
    fn slice_follows_js_end_semantics() {
        assert_eq!(utf16_slice_from_zero("abcdef", 3), "abc");
        assert_eq!(utf16_slice_from_zero("abcdef", -2), "abcd");
        assert_eq!(utf16_slice_from_zero("abcdef", 99), "abcdef");
        assert_eq!(utf16_slice_from_zero("abcdef", 0), "");
        assert_eq!(utf16_slice_from_zero("abcdef", -99), "");
        // 切点落在代理对中间：回退到代理对起点（Node 会留下半个代理，见函数文档）
        assert_eq!(utf16_slice_from_zero("a🐱b", 2), "a");
    }

    #[test]
    fn trim_covers_the_ecmascript_set() {
        assert_eq!(js_trim("\u{feff} a \u{00a0}"), "a");
        assert_eq!(js_trim_end("a \u{2028}"), "a");
        // U+0085 不是 ECMAScript 空白
        assert_eq!(js_trim("\u{0085}a"), "\u{0085}a");
    }

    #[test]
    fn numbers_render_like_js() {
        assert_eq!(js_number_to_string(1.0), "1");
        assert_eq!(js_number_to_string(-0.0), "0");
        assert_eq!(js_number_to_string(1.5), "1.5");
        assert_eq!(js_number_to_string(12.0), "12");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(1e-7), "1e-7");
        assert_eq!(js_number_to_string(f64::NAN), "NaN");
    }

    #[test]
    fn template_string_matches_to_string() {
        assert_eq!(js_to_string(&json!("x")), "x");
        assert_eq!(js_to_string(&json!(5)), "5");
        assert_eq!(js_to_string(&json!(null)), "null");
        assert_eq!(js_to_string(&json!([1, null, "a"])), "1,,a");
        assert_eq!(js_to_string(&json!({"a": 1})), "[object Object]");
    }

    #[test]
    fn base64_decode_matches_node() {
        assert_eq!(base64_decode("aGk="), b"hi");
        assert_eq!(base64_decode("aGk"), b"hi");
        assert_eq!(base64_decode("aG k="), b"hi");
        assert_eq!(base64_decode("aG*k="), b"hi");
        assert_eq!(base64_decode("*aGk="), b"hi");
        // `=` 收尾：后面的内容不再解码
        assert_eq!(base64_decode("aGk=aGk="), b"hi");
        assert_eq!(base64_decode("AA==AA=="), vec![0u8]);
        assert_eq!(base64_decode("_-9"), vec![0xff, 0xef]);
        assert_eq!(base64_decode("a"), Vec::<u8>::new());
        assert_eq!(base64_decode("aGkXY=").len(), 3);
    }

    #[test]
    fn atob_validity_matches_the_forgiving_decoder() {
        assert!(is_valid_atob("aGk="));
        assert!(is_valid_atob("aGk"));
        assert!(is_valid_atob("aG k="));
        assert!(!is_valid_atob("aG*k="));
        assert!(!is_valid_atob("a"));
        assert!(!is_valid_atob("aGk==="));
    }

    #[test]
    fn sort_orders_by_utf16_code_units() {
        // U+1F600 的首码元是 0xD83D，比 U+FF5E 的 0xFF5E 小：UTF-16 序里 emoji 在前，
        // 而 UTF-8 字节序（0xF0… > 0xEF…）恰好相反
        let mut names = vec!["b", "a", "\u{FF5E}", "\u{1F600}"];
        names.sort_by(|left, right| cmp_utf16(left, right));
        assert_eq!(names, vec!["a", "b", "\u{1F600}", "\u{FF5E}"]);
    }
}
