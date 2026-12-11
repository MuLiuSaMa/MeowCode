//! `JSON.parse` 的等价物：解析 `plugin.json` 时错误文案必须与 V8 逐字一致
//! （↔ `src/plugins/loader.ts:102` 的 `plugin.json is not valid JSON: ${error.message}`）。
//!
//! 只用于 manifest 校验，不需要保留数字精度：V8 的 JSON 数字最终是 IEEE-754 double，
//! 溢出成 `Infinity` 也算解析成功（`2e999999`）。这里同样用 `f64` 承载。
//!
//! # 与 V8 对齐的点
//!
//! - **位置是 UTF-16 码元下标**（`"😀"` 占 2 个位置），`line` / `column` 从 1 开始；
//! - `Unexpected token '<c>', "<最后 10 个码元 + 该字符>" is not valid JSON`，
//!   窗口不足 10 个码元时不加 `...`；
//! - 结构性错误的措辞与检测点：EOF 在「对象头 / 逗号后 / 键后 / 值后 / 字符串内」
//!   分别给不同的消息（`{"a":1,` 是 `Expected double-quoted property name`，
//!   `{"a":` 才是 `Unexpected end of JSON input`）；
//! - 重复键保留**最后一个**值（V8 的 JSON.parse 语义）。
//!
//! # 已知偏差
//!
//! `JSON.parse` 能产出孤立代理项（`"\ud800"`），Rust `String` 不能。这里按
//! `String::from_utf16_lossy` 换成 U+FFFD；合法代理对正常合并。manifest 的字段都是
//! 普通文本，孤立代理项只会出现在错误消息的 `String(value)` 里。

use std::fmt;

/// `JSON.parse` 的结果。对象用 `Vec` 保留插入顺序，`get` 反向查找实现「后写的值生效」。
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            Self::Object(entries) => entries
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }

    /// `typeof value === "object"`：数组也算，null 不算（Node 的 `!parsed || typeof ...`）。
    pub fn is_object_like(&self) -> bool {
        matches!(self, Self::Object(_) | Self::Array(_))
    }

    /// `String(value)`：只用于 `unknown permission: ${String(value)}`。
    pub fn js_string(&self) -> String {
        match self {
            Self::Null => "null".to_owned(),
            Self::Bool(value) => value.to_string(),
            Self::Number(number) => js_number_to_string(*number),
            Self::String(text) => text.clone(),
            Self::Array(items) => items
                .iter()
                .map(JsonValue::js_string)
                .collect::<Vec<_>>()
                .join(","),
            Self::Object(_) => "[object Object]".to_owned(),
        }
    }
}

fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    format!("{value}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError {
    pub message: String,
}

impl fmt::Display for JsonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for JsonError {}

impl JsonError {
    fn unexpected_end() -> Self {
        Self {
            message: "Unexpected end of JSON input".to_owned(),
        }
    }
}

/// `JSON.parse(text)`。
pub fn parse(text: &str) -> Result<JsonValue, JsonError> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut parser = Parser {
        units: &units,
        pos: 0,
    };
    let value = parser.parse_value()?;
    parser.skip_whitespace();
    if parser.pos != units.len() {
        return Err(parser.after_json(parser.pos));
    }
    Ok(value)
}

struct Parser<'a> {
    units: &'a [u16],
    pos: usize,
}

fn unit(character: char) -> u16 {
    character as u16
}

fn is_digit(value: u16) -> bool {
    (unit('0')..=unit('9')).contains(&value)
}

fn hex_value(value: u16) -> Option<u32> {
    match value {
        v if (unit('0')..=unit('9')).contains(&v) => Some(u32::from(v - unit('0'))),
        v if (unit('a')..=unit('f')).contains(&v) => Some(u32::from(v - unit('a')) + 10),
        v if (unit('A')..=unit('F')).contains(&v) => Some(u32::from(v - unit('A')) + 10),
        _ => None,
    }
}

impl Parser<'_> {
    fn len(&self) -> usize {
        self.units.len()
    }

    fn skip_whitespace(&mut self) {
        while let Some(&value) = self.units.get(self.pos) {
            if !matches!(value, 0x20 | 0x09 | 0x0A | 0x0D) {
                break;
            }
            self.pos += 1;
        }
    }

    fn line_column(&self, position: usize) -> (usize, usize) {
        let mut line = 1usize;
        let mut last_break = None;
        for (index, &value) in self.units.iter().take(position).enumerate() {
            if value == unit('\n') {
                line += 1;
                last_break = Some(index);
            }
        }
        let column = match last_break {
            Some(index) => position - index,
            None => position + 1,
        };
        (line, column)
    }

    /// `Unexpected non-whitespace character after JSON at position N (line L column C)`：
    /// 这句话里的 `JSON` 是前缀的一部分，不能再套 [`Parser::located`]。
    fn after_json(&self, position: usize) -> JsonError {
        let (line, column) = self.line_column(position);
        JsonError {
            message: format!(
                "Unexpected non-whitespace character after JSON at position {position} (line {line} column {column})"
            ),
        }
    }

    /// `"<prefix> in JSON at position N (line L column C)"`。
    fn located(&self, position: usize, prefix: &str) -> JsonError {
        let (line, column) = self.line_column(position);
        JsonError {
            message: format!(
                "{prefix} in JSON at position {position} (line {line} column {column})"
            ),
        }
    }

    fn unexpected_token(&self, position: usize) -> JsonError {
        let character = char::from_u32(u32::from(self.units[position])).unwrap_or('\u{FFFD}');
        let start = position.saturating_sub(10);
        let snippet = String::from_utf16_lossy(&self.units[start..=position]);
        let ellipsis = if start > 0 { "..." } else { "" };
        JsonError {
            message: format!(
                "Unexpected token '{character}', {ellipsis}\"{snippet}\" is not valid JSON"
            ),
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, JsonError> {
        self.skip_whitespace();
        let Some(&value) = self.units.get(self.pos) else {
            return Err(JsonError::unexpected_end());
        };
        match value {
            v if v == unit('{') => self.parse_object(),
            v if v == unit('[') => self.parse_array(),
            v if v == unit('"') => self.parse_string().map(JsonValue::String),
            v if v == unit('t') => self.parse_literal("true", JsonValue::Bool(true)),
            v if v == unit('f') => self.parse_literal("false", JsonValue::Bool(false)),
            v if v == unit('n') => self.parse_literal("null", JsonValue::Null),
            v if v == unit('-') || is_digit(v) => self.parse_number(),
            _ => Err(self.unexpected_token(self.pos)),
        }
    }

    fn parse_literal(&mut self, word: &str, value: JsonValue) -> Result<JsonValue, JsonError> {
        for (offset, expected) in word.bytes().enumerate() {
            let position = self.pos + offset;
            let Some(&actual) = self.units.get(position) else {
                return Err(JsonError::unexpected_end());
            };
            if actual != u16::from(expected) {
                return Err(self.unexpected_token(position));
            }
        }
        self.pos += word.len();
        Ok(value)
    }

    fn parse_object(&mut self) -> Result<JsonValue, JsonError> {
        self.pos += 1; // `{`
        self.skip_whitespace();
        let mut entries: Vec<(String, JsonValue)> = Vec::new();
        let mut first = true;
        loop {
            let expected_key = if first {
                "Expected property name or '}'"
            } else {
                "Expected double-quoted property name"
            };
            match self.units.get(self.pos) {
                Some(&value) if value == unit('}') && first => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                Some(&value) if value == unit('"') => {}
                _ => return Err(self.located(self.pos, expected_key)),
            }
            let key = self.parse_string()?;
            self.skip_whitespace();
            if self.units.get(self.pos) != Some(&unit(':')) {
                return Err(self.located(self.pos, "Expected ':' after property name"));
            }
            self.pos += 1;
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_whitespace();
            match self.units.get(self.pos) {
                Some(&value) if value == unit('}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                Some(&value) if value == unit(',') => {
                    self.pos += 1;
                    self.skip_whitespace();
                    first = false;
                }
                _ => {
                    return Err(self.located(self.pos, "Expected ',' or '}' after property value"));
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, JsonError> {
        self.pos += 1; // `[`
        self.skip_whitespace();
        if self.units.get(self.pos).is_none() {
            return Err(JsonError::unexpected_end());
        }
        if self.units.get(self.pos) == Some(&unit(']')) {
            self.pos += 1;
            return Ok(JsonValue::Array(Vec::new()));
        }
        let mut items = Vec::new();
        loop {
            items.push(self.parse_value()?);
            self.skip_whitespace();
            match self.units.get(self.pos) {
                Some(&value) if value == unit(']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                Some(&value) if value == unit(',') => {
                    self.pos += 1;
                    self.skip_whitespace();
                }
                _ => {
                    return Err(self.located(self.pos, "Expected ',' or ']' after array element"));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, JsonError> {
        self.pos += 1; // `"`
        let mut decoded: Vec<u16> = Vec::new();
        loop {
            let Some(&value) = self.units.get(self.pos) else {
                return Err(self.located(self.len(), "Unterminated string"));
            };
            if value == unit('"') {
                self.pos += 1;
                return Ok(String::from_utf16_lossy(&decoded));
            }
            if value == unit('\\') {
                self.pos += 1;
                let Some(&escaped) = self.units.get(self.pos) else {
                    return Err(JsonError::unexpected_end());
                };
                match escaped {
                    v if v == unit('"') => decoded.push(unit('"')),
                    v if v == unit('\\') => decoded.push(unit('\\')),
                    v if v == unit('/') => decoded.push(unit('/')),
                    v if v == unit('b') => decoded.push(0x08),
                    v if v == unit('f') => decoded.push(0x0C),
                    v if v == unit('n') => decoded.push(0x0A),
                    v if v == unit('r') => decoded.push(0x0D),
                    v if v == unit('t') => decoded.push(0x09),
                    v if v == unit('u') => {
                        self.pos += 1;
                        let mut code = 0u32;
                        for _ in 0..4 {
                            let Some(digit) = self.units.get(self.pos).copied().and_then(hex_value)
                            else {
                                return Err(self.located(self.pos, "Bad Unicode escape"));
                            };
                            code = code * 16 + digit;
                            self.pos += 1;
                        }
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.units.get(self.pos) == Some(&unit('\\'))
                            && self.units.get(self.pos + 1) == Some(&unit('u'))
                        {
                            let mut low = 0u32;
                            let mut valid_low = true;
                            for offset in 0..4 {
                                let Some(digit) = self
                                    .units
                                    .get(self.pos + 2 + offset)
                                    .copied()
                                    .and_then(hex_value)
                                else {
                                    valid_low = false;
                                    break;
                                };
                                low = low * 16 + digit;
                            }
                            if valid_low && (0xDC00..=0xDFFF).contains(&low) {
                                self.pos += 6;
                                let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                let mut buffer = [0u16; 2];
                                decoded.extend_from_slice(
                                    char::from_u32(combined)
                                        .unwrap_or('\u{FFFD}')
                                        .encode_utf16(&mut buffer),
                                );
                                continue;
                            }
                        }
                        if let Some(character) = char::from_u32(code) {
                            let mut buffer = [0u16; 2];
                            decoded.extend_from_slice(character.encode_utf16(&mut buffer));
                        } else {
                            decoded.push(u16::try_from(code).unwrap_or(0xFFFD));
                        }
                        continue;
                    }
                    _ => return Err(self.located(self.pos, "Bad escaped character")),
                }
                self.pos += 1;
                continue;
            }
            if value < 0x20 {
                return Err(self.located(self.pos, "Bad control character in string literal"));
            }
            decoded.push(value);
            self.pos += 1;
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue, JsonError> {
        let start = self.pos;
        if self.units.get(self.pos) == Some(&unit('-')) {
            self.pos += 1;
            if self
                .units
                .get(self.pos)
                .copied()
                .is_none_or(|value| !is_digit(value))
            {
                return Err(self.located(self.pos, "No number after minus sign"));
            }
        }
        if self.units.get(self.pos) == Some(&unit('0')) {
            self.pos += 1;
            if self.units.get(self.pos).copied().is_some_and(is_digit) {
                return Err(self.located(self.pos, "Unexpected number"));
            }
        } else {
            while self.units.get(self.pos).copied().is_some_and(is_digit) {
                self.pos += 1;
            }
        }
        if self.units.get(self.pos) == Some(&unit('.')) {
            self.pos += 1;
            if self
                .units
                .get(self.pos)
                .copied()
                .is_none_or(|value| !is_digit(value))
            {
                return Err(self.located(self.pos, "Unterminated fractional number"));
            }
            while self.units.get(self.pos).copied().is_some_and(is_digit) {
                self.pos += 1;
            }
        }
        if matches!(self.units.get(self.pos), Some(&value) if value == unit('e') || value == unit('E'))
        {
            self.pos += 1;
            if matches!(self.units.get(self.pos), Some(&value) if value == unit('+') || value == unit('-'))
            {
                self.pos += 1;
            }
            if self
                .units
                .get(self.pos)
                .copied()
                .is_none_or(|value| !is_digit(value))
            {
                return Err(self.located(self.pos, "Exponent part is missing a number"));
            }
            while self.units.get(self.pos).copied().is_some_and(is_digit) {
                self.pos += 1;
            }
        }
        let text = String::from_utf16_lossy(&self.units[start..self.pos]);
        let number = text.parse::<f64>().unwrap_or(f64::NAN);
        Ok(JsonValue::Number(number))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_of(text: &str) -> String {
        parse(text).expect_err("必须解析失败").message
    }

    #[test]
    fn structural_messages_match_v8() {
        assert_eq!(
            error_of("{"),
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)"
        );
        assert_eq!(
            error_of("{ not json"),
            "Expected property name or '}' in JSON at position 2 (line 1 column 3)"
        );
        assert_eq!(
            error_of("{\"a\":1,}"),
            "Expected double-quoted property name in JSON at position 7 (line 1 column 8)"
        );
        assert_eq!(
            error_of("{\"a\" 1}"),
            "Expected ':' after property name in JSON at position 5 (line 1 column 6)"
        );
        assert_eq!(
            error_of("{\"a\":1 \"b\":2}"),
            "Expected ',' or '}' after property value in JSON at position 7 (line 1 column 8)"
        );
        assert_eq!(
            error_of("[1 2]"),
            "Expected ',' or ']' after array element in JSON at position 3 (line 1 column 4)"
        );
        assert_eq!(
            error_of("{\"a\":1} x"),
            "Unexpected non-whitespace character after JSON at position 8 (line 1 column 9)"
        );
        assert_eq!(error_of(""), "Unexpected end of JSON input");
        assert_eq!(error_of("{\"a\":"), "Unexpected end of JSON input");
        assert_eq!(error_of("[1,"), "Unexpected end of JSON input");
    }

    #[test]
    fn token_messages_use_a_ten_unit_window() {
        assert_eq!(
            error_of("[1,]"),
            "Unexpected token ']', \"[1,]\" is not valid JSON"
        );
        assert_eq!(
            error_of("{\"a\":}"),
            "Unexpected token '}', \"{\"a\":}\" is not valid JSON"
        );
        assert_eq!(
            error_of("{\"aaaaaaaaaaaaaaaaaaaaaaaaaaaa\":}"),
            "Unexpected token '}', ...\"aaaaaaaa\":}\" is not valid JSON"
        );
        assert_eq!(
            error_of("trux"),
            "Unexpected token 'x', \"trux\" is not valid JSON"
        );
    }

    #[test]
    fn string_and_number_messages_match_v8() {
        assert_eq!(
            error_of("\"abc"),
            "Unterminated string in JSON at position 4 (line 1 column 5)"
        );
        assert_eq!(
            error_of("\"a\nb\""),
            "Bad control character in string literal in JSON at position 2 (line 1 column 3)"
        );
        assert_eq!(
            error_of("\"\\u12\""),
            "Bad Unicode escape in JSON at position 5 (line 1 column 6)"
        );
        assert_eq!(
            error_of("\"\\uZZZZ\""),
            "Bad Unicode escape in JSON at position 3 (line 1 column 4)"
        );
        assert_eq!(
            error_of("\"\\x41\""),
            "Bad escaped character in JSON at position 2 (line 1 column 3)"
        );
        assert_eq!(
            error_of("01"),
            "Unexpected number in JSON at position 1 (line 1 column 2)"
        );
        assert_eq!(
            error_of("1."),
            "Unterminated fractional number in JSON at position 2 (line 1 column 3)"
        );
        assert_eq!(
            error_of("1e"),
            "Exponent part is missing a number in JSON at position 2 (line 1 column 3)"
        );
        assert_eq!(
            error_of("-"),
            "No number after minus sign in JSON at position 1 (line 1 column 2)"
        );
    }

    #[test]
    fn positions_are_utf16_units_and_columns_restart_after_newlines() {
        assert_eq!(
            error_of("{\"a\":\"😀😀\",}"),
            "Expected double-quoted property name in JSON at position 12 (line 1 column 13)"
        );
        assert_eq!(
            error_of("{\"a\":1,\n\"b\":2,\n}"),
            "Expected double-quoted property name in JSON at position 15 (line 3 column 1)"
        );
    }

    #[test]
    fn duplicate_keys_keep_the_last_value() {
        let value = parse("{\"a\":1,\"a\":2}").unwrap();
        assert_eq!(value.get("a").and_then(JsonValue::as_f64), Some(2.0));
    }

    #[test]
    fn overflowing_numbers_parse_to_infinity() {
        let value = parse("2e999999").unwrap();
        assert_eq!(value.as_f64(), Some(f64::INFINITY));
    }
}
