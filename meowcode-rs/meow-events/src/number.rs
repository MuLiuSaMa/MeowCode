//! JS `number` 的线上写法。
//!
//! 事件里所有 `number` 字段在 Node 侧都是 double，`JSON.stringify` 走的是 ECMAScript
//! `Number::toString`：最短往返十进制 + 固定的分段规则（`1e21` → `1e+21`、
//! `1e-7` → `1e-7`、`1e20` 展开成 21 位整数）。serde_json 用 ryu，`1e21` 会写成 `1e21`，
//! 回放出来和 Node 对不上，所以这里自己算文本、再用 `RawValue` 原样吐出去。
//!
//! `RawValue` 依赖 workspace 已开启的 `raw_value` 特性。

use std::fmt;

use serde::de::{self, Visitor};
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

/// 一个 JS `number`（IEEE-754 double）。
///
/// 用 f64 而不是 i64/u64：Node 侧只有 double，超出 2^53 的整数在 JS 里本来就已经丢精度，
/// 沿用整数类型反而会写出 Node 永远产生不了的字面量。
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Default)]
pub struct JsNumber(f64);

impl JsNumber {
    pub const fn new(value: f64) -> Self {
        Self(value)
    }

    pub const fn value(self) -> f64 {
        self.0
    }
}

impl From<f64> for JsNumber {
    fn from(value: f64) -> Self {
        Self(value)
    }
}

impl From<i64> for JsNumber {
    fn from(value: i64) -> Self {
        Self(value as f64)
    }
}

impl From<u64> for JsNumber {
    fn from(value: u64) -> Self {
        Self(value as f64)
    }
}

impl From<i32> for JsNumber {
    fn from(value: i32) -> Self {
        Self(f64::from(value))
    }
}

impl From<u32> for JsNumber {
    fn from(value: u32) -> Self {
        Self(f64::from(value))
    }
}

impl From<usize> for JsNumber {
    fn from(value: usize) -> Self {
        Self(value as f64)
    }
}

impl Serialize for JsNumber {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // RawValue 让文本原样进入输出，不经过 serde_json 的数字格式化
        match RawValue::from_string(js_number_text(self.0)) {
            Ok(raw) => raw.serialize(serializer),
            Err(error) => Err(S::Error::custom(error)),
        }
    }
}

impl<'de> Deserialize<'de> for JsNumber {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JsNumberVisitor;

        impl Visitor<'_> for JsNumberVisitor {
            type Value = JsNumber;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JS number")
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<JsNumber, E> {
                Ok(JsNumber(value as f64))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<JsNumber, E> {
                Ok(JsNumber(value as f64))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<JsNumber, E> {
                Ok(JsNumber(value))
            }
        }

        deserializer.deserialize_any(JsNumberVisitor)
    }
}

/// 按 ECMAScript `Number::toString` 产出 `JSON.stringify` 会写的那串文本。
///
/// 非有限值写 `null`（`JSON.stringify(NaN)` 就是 `null`）；`0` 与 `-0` 都写 `0`。
pub fn js_number_text(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }

    let negative = value.is_sign_negative();
    // Rust 的 f64 Display 给的是最短往返十进制，且恒为定点写法（不出科学计数法），
    // 正好拿来反推规范里的 s / k / n。
    let repr = value.abs().to_string();
    let (int_part, frac_part) = match repr.split_once('.') {
        Some((int_part, frac_part)) => (int_part, frac_part),
        None => (repr.as_str(), ""),
    };

    // value = digits（视为整数）× 10^exponent
    let mut digits: String = int_part.chars().chain(frac_part.chars()).collect();
    let mut exponent = -(frac_part.len() as i64);

    // 前导 0 不改变数值；尾随 0 每去掉一位，指数 +1 —— 规范要求 k 尽量小
    let leading_zeros = digits.len() - digits.trim_start_matches('0').len();
    digits.drain(..leading_zeros);
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
        exponent += 1;
    }

    let k = digits.len() as i64;
    // 规范里 value = s × 10^(n-k)，所以 n = k + exponent
    let n = k + exponent;

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        let split = n as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let power = n - 1;
        out.push(if power >= 0 { '+' } else { '-' });
        out.push_str(&power.unsigned_abs().to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::js_number_text;

    #[test]
    fn 整数与小数按_js_写法() {
        assert_eq!(js_number_text(0.0), "0");
        assert_eq!(js_number_text(-0.0), "0");
        assert_eq!(js_number_text(1.0), "1");
        assert_eq!(js_number_text(-1.0), "-1");
        assert_eq!(js_number_text(100.0), "100");
        assert_eq!(js_number_text(123.456), "123.456");
        assert_eq!(js_number_text(0.5), "0.5");
        assert_eq!(js_number_text(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(js_number_text(1.0 / 3.0), "0.3333333333333333");
    }

    #[test]
    fn 指数分段与_js_一致() {
        assert_eq!(js_number_text(1e20), "100000000000000000000");
        assert_eq!(js_number_text(1e21), "1e+21");
        assert_eq!(js_number_text(1e-6), "0.000001");
        assert_eq!(js_number_text(1e-7), "1e-7");
        assert_eq!(js_number_text(5e-324), "5e-324");
        assert_eq!(
            js_number_text(1.7976931348623157e308),
            "1.7976931348623157e+308"
        );
        assert_eq!(js_number_text(-1e21), "-1e+21");
    }

    #[test]
    fn 超出安全整数范围按_double_舍入() {
        // JS 里 9007199254740993 本来就存成 9007199254740992
        assert_eq!(js_number_text(9007199254740993.0), "9007199254740992");
        assert_eq!(
            js_number_text(12345678901234567890.0),
            "12345678901234567000"
        );
    }

    #[test]
    fn 非有限值写_null() {
        assert_eq!(js_number_text(f64::NAN), "null");
        assert_eq!(js_number_text(f64::INFINITY), "null");
        assert_eq!(js_number_text(f64::NEG_INFINITY), "null");
    }
}
