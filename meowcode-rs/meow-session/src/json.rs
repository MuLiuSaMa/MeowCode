//! 与 `JSON.stringify` / `JSON.parse` 逐字节对齐的最小 JSON 层。
//!
//! 会话文件是 Node 用 `JSON.stringify(entry)` 一行行写出来的，Rust 侧只要差一个字节
//! （键序、数字写法、某个控制字符转不转义）就是另一份文件。所以这一层不依赖 serde_json
//! 的序列化器——它按 ECMAScript 的规则自己写：
//!
//! - **键序 = 插入序**：`{ ...event, seq }` 这类展开把 `seq` 放在末尾，覆盖已有键时保留原位置。
//!   用 `Vec<(String, JsValue)>` 而不是 `HashMap`，也不需要 `preserve_order` 特性。
//! - **数字 = JS 的 `Number::toString`**：JS 里 `1.0` 写成 `1`、`1e21` 写成 `1e+21`、`1e-7` 写成
//!   `1e-7`；Rust 的 `{}` / serde_json 分别是 `1.0` 与 `1e21`。整数与浮点都统一存成 `f64`——
//!   JS 的 number 本来就只有双精度，超过 2^53 的整数本来就会被舍入。
//! - **字符串 = UTF-16 码元序列**：JS 的 `.slice()`、`.length` 都按码元算，`PARTIAL_MAX_CHARS`
//!   的截断会把代理对劈成两半，落盘时是 `\ud83d` 这样的孤立代理转义。Rust 的 `String` 装不下
//!   孤立代理，所以字符串统一按 UTF-16 存。
//! - **`undefined` 参与序列化时消失**：对象里被丢弃（`{ a: undefined }` → `{}`），数组里变
//!   `null`（`[undefined]` → `[null]`）。这是 `stripMessageAssets` 能「整键移除」的基础。
//!
//! 解析器同样自己写：`JSON.parse` 接受孤立代理转义并原样保留，serde_json 会直接报错，
//! 而 `readPartial` 读到的正是被截断劈开的半截文本——解析失败会被 Node 当成「没有 partial」，
//! 那是行为差异，不是实现细节。

use std::fmt;

/// 一段 JS 字符串：UTF-16 码元序列（与 Node 的 `string` 同构）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsString {
    units: Vec<u16>,
}

impl JsString {
    pub fn new(units: Vec<u16>) -> Self {
        Self { units }
    }

    pub fn units(&self) -> &[u16] {
        &self.units
    }

    /// `String.prototype.length`。
    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// `text.slice(0, end)`：按码元截断，可能把代理对劈开。
    pub fn slice_to(&self, end: usize) -> JsString {
        let end = end.min(self.units.len());
        JsString::new(self.units[..end].to_vec())
    }

    /// 能无损还原成 Rust `String` 时返回它；含孤立代理时返回 `None`。
    pub fn to_utf8(&self) -> Option<String> {
        let mut out = String::with_capacity(self.units.len());
        let mut index = 0;
        while index < self.units.len() {
            let unit = self.units[index];
            match unit {
                0xD800..=0xDBFF => {
                    let next = self.units.get(index + 1).copied();
                    match next {
                        Some(low @ 0xDC00..=0xDFFF) => {
                            let code = 0x10000
                                + (u32::from(unit) - 0xD800) * 0x400
                                + (u32::from(low) - 0xDC00);
                            out.push(char::from_u32(code)?);
                            index += 2;
                        }
                        _ => return None,
                    }
                }
                0xDC00..=0xDFFF => return None,
                _ => {
                    out.push(char::from_u32(u32::from(unit))?);
                    index += 1;
                }
            }
        }
        Some(out)
    }

    /// 尽力还原：孤立代理换成 U+FFFD（只用于日志与断言上下文，不参与落盘）。
    pub fn to_string_lossy(&self) -> String {
        let mut out = String::with_capacity(self.units.len());
        let mut index = 0;
        while index < self.units.len() {
            let unit = self.units[index];
            match unit {
                0xD800..=0xDBFF => match self.units.get(index + 1).copied() {
                    Some(low @ 0xDC00..=0xDFFF) => {
                        let code = 0x10000
                            + (u32::from(unit) - 0xD800) * 0x400
                            + (u32::from(low) - 0xDC00);
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        index += 2;
                    }
                    _ => {
                        out.push('\u{FFFD}');
                        index += 1;
                    }
                },
                0xDC00..=0xDFFF => {
                    out.push('\u{FFFD}');
                    index += 1;
                }
                _ => {
                    out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'));
                    index += 1;
                }
            }
        }
        out
    }

    /// `text.startsWith(prefix)`。
    pub fn starts_with(&self, prefix: &str) -> bool {
        let prefix: Vec<u16> = prefix.encode_utf16().collect();
        self.units.len() >= prefix.len() && self.units[..prefix.len()] == prefix[..]
    }
}

impl From<&str> for JsString {
    fn from(value: &str) -> Self {
        Self::new(value.encode_utf16().collect())
    }
}

impl From<String> for JsString {
    fn from(value: String) -> Self {
        Self::new(value.encode_utf16().collect())
    }
}

impl fmt::Display for JsString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_string_lossy())
    }
}

/// 键序稳定的 JSON 对象：键序即插入序，覆盖已有键时保留原位置（JS 展开的语义）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JsObject {
    entries: Vec<(String, JsValue)>,
}

impl JsObject {
    pub fn new() -> Self {
        Self::default()
    }

    /// 写入一个键：已存在则就地覆盖（位置不变），否则追加到末尾。
    pub fn set(&mut self, key: impl Into<String>, value: JsValue) {
        let key = key.into();
        if let Some(slot) = self.entries.iter_mut().find(|(name, _)| *name == key) {
            slot.1 = value;
        } else {
            self.entries.push((key, value));
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsValue> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn has(&self, key: &str) -> bool {
        self.entries.iter().any(|(name, _)| name == key)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(name, _)| name.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &JsValue)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// JS 值在会话落盘场景里会用到的子集。
#[derive(Clone, Debug, PartialEq)]
pub enum JsValue {
    /// `undefined`：对象里被丢弃、数组里变 `null`。
    Undefined,
    Null,
    Bool(bool),
    /// JS 的 number 只有双精度；整数也是。
    Number(f64),
    String(JsString),
    Array(Vec<JsValue>),
    Object(JsObject),
}

impl JsValue {
    pub fn string(value: impl Into<JsString>) -> Self {
        JsValue::String(value.into())
    }

    pub fn number(value: impl Into<f64>) -> Self {
        JsValue::Number(value.into())
    }

    pub fn array(values: Vec<JsValue>) -> Self {
        JsValue::Array(values)
    }

    pub fn object(object: JsObject) -> Self {
        JsValue::Object(object)
    }

    pub fn as_object(&self) -> Option<&JsObject> {
        match self {
            JsValue::Object(object) => Some(object),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsValue]> {
        match self {
            JsValue::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_string(&self) -> Option<&JsString> {
        match self {
            JsValue::String(text) => Some(text),
            _ => None,
        }
    }

    /// 读对象字段；非对象一律 `None`（对应 JS 里读属性得到 `undefined`）。
    pub fn get(&self, key: &str) -> Option<&JsValue> {
        self.as_object().and_then(|object| object.get(key))
    }

    /// `value.length`：数组取元素个数，字符串取 UTF-16 码元数，其余 `undefined`（0）。
    pub fn js_length(&self) -> usize {
        match self {
            JsValue::Array(items) => items.len(),
            JsValue::String(text) => text.len(),
            _ => 0,
        }
    }

    /// JS 的真值判断：`undefined` / `null` / `false` / `0` / `NaN` / `""` 为假。
    pub fn is_truthy(&self) -> bool {
        match self {
            JsValue::Undefined | JsValue::Null => false,
            JsValue::Bool(value) => *value,
            JsValue::Number(value) => *value != 0.0 && !value.is_nan(),
            JsValue::String(text) => !text.is_empty(),
            JsValue::Array(_) | JsValue::Object(_) => true,
        }
    }

    /// `value ?? fallback`：`null` 与 `undefined` 取兜底。
    pub fn nullish_or<'a>(&'a self, fallback: &'a JsValue) -> &'a JsValue {
        match self {
            JsValue::Undefined | JsValue::Null => fallback,
            other => other,
        }
    }

    /// `JSON.stringify(value)`；顶层 `undefined` 返回 `None`（Node 那里是 `undefined` 而不是字符串）。
    pub fn stringify(&self) -> Option<String> {
        let mut out = String::new();
        if write_value(&mut out, self) {
            Some(out)
        } else {
            None
        }
    }

    /// `JSON.parse(text)`。
    pub fn parse(text: &str) -> Result<JsValue, ParseError> {
        Parser::new(text).parse_document()
    }
}

impl From<&str> for JsValue {
    fn from(value: &str) -> Self {
        JsValue::String(value.into())
    }
}

impl From<String> for JsValue {
    fn from(value: String) -> Self {
        JsValue::String(value.into())
    }
}

impl From<bool> for JsValue {
    fn from(value: bool) -> Self {
        JsValue::Bool(value)
    }
}

impl From<f64> for JsValue {
    fn from(value: f64) -> Self {
        JsValue::Number(value)
    }
}

impl From<i64> for JsValue {
    fn from(value: i64) -> Self {
        JsValue::Number(value as f64)
    }
}

impl From<usize> for JsValue {
    fn from(value: usize) -> Self {
        JsValue::Number(value as f64)
    }
}

/// `JSON.parse` 失败。Node 会抛 `SyntaxError`，这里只保留一句可读的说明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub offset: usize,
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} at {}", self.message, self.offset)
    }
}

impl std::error::Error for ParseError {}

fn write_value(out: &mut String, value: &JsValue) -> bool {
    match value {
        JsValue::Undefined => false,
        JsValue::Null => {
            out.push_str("null");
            true
        }
        JsValue::Bool(true) => {
            out.push_str("true");
            true
        }
        JsValue::Bool(false) => {
            out.push_str("false");
            true
        }
        JsValue::Number(number) => {
            out.push_str(&format_js_number(*number));
            true
        }
        JsValue::String(text) => {
            write_json_string(out, text.units());
            true
        }
        JsValue::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                // 数组里的 undefined / 函数 / symbol 一律写成 null
                if !write_value(out, item) {
                    out.push_str("null");
                }
            }
            out.push(']');
            true
        }
        JsValue::Object(object) => {
            out.push('{');
            let mut first = true;
            for (key, item) in object.iter() {
                // 对象里 undefined 值的键整键消失
                if matches!(item, JsValue::Undefined) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                write_json_string(out, &key.encode_utf16().collect::<Vec<u16>>());
                out.push(':');
                write_value(out, item);
            }
            out.push('}');
            true
        }
    }
}

/// `JSON.stringify` 的字符串字面量：`"` 与 `\` 转义、控制字符用短形式或 `\u00xx`、
/// 孤立代理写成 `\udxxx`（V8 用小写十六进制），其余原样输出 UTF-8。
fn write_json_string(out: &mut String, units: &[u16]) {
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

/// `Number::toString`（ECMA-262）：先取最短往返数字串，再按 21 位阈值决定小数 / 指数写法。
/// 非有限值按 `JSON.stringify` 的规则写成 `null`。
pub fn format_js_number(value: f64) -> String {
    if value.is_nan() || value.is_infinite() {
        return "null".to_owned();
    }
    // 0 与 -0 都写成 "0"
    if value == 0.0 {
        return "0".to_owned();
    }
    let negative = value < 0.0;
    // Rust 的 `{:e}` 给的就是最短往返数字串（与 Display 同一套算法，只是换成科学计数法）
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("Rust 的 LowerExp 一定带指数部分");
    let exponent: i32 = exponent.parse().expect("指数是十进制整数");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    // n：数字串对应的十进制指数（值 = 0.digits × 10^n）
    let n = exponent + 1;

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        // 整数：补零到 n 位
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        // 小数点落在数字串中间
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        // 0.000ddd 形式
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        // 指数形式：指数永远带符号（1e+21 / 1e-7）
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let e = n - 1;
        out.push(if e >= 0 { '+' } else { '-' });
        out.push_str(&e.abs().to_string());
    }
    out
}

/// 递归下降的 JSON 解析器（`JSON.parse` 的语义：严格语法，但保留孤立代理）。
struct Parser<'a> {
    text: &'a [u8],
    source: &'a str,
    offset: usize,
    depth: usize,
}

/// 嵌套深度上限：Node 没有这个限制，但会话文件里的条目最多几层；防住栈溢出比逐字节对齐重要。
const MAX_DEPTH: usize = 256;

impl<'a> Parser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            text: source.as_bytes(),
            source,
            offset: 0,
            depth: 0,
        }
    }

    fn parse_document(&mut self) -> Result<JsValue, ParseError> {
        self.skip_whitespace();
        let value = self.parse_value()?;
        self.skip_whitespace();
        if self.offset != self.text.len() {
            return Err(self.error("JSON 结尾有多余内容"));
        }
        Ok(value)
    }

    fn error(&self, message: &str) -> ParseError {
        ParseError {
            message: message.to_owned(),
            offset: self.offset,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.offset).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.offset += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), ParseError> {
        if self.peek() == Some(byte) {
            self.offset += 1;
            Ok(())
        } else {
            Err(self.error(&format!("期待 `{}`", byte as char)))
        }
    }

    fn parse_value(&mut self) -> Result<JsValue, ParseError> {
        if self.depth > MAX_DEPTH {
            return Err(self.error("嵌套过深"));
        }
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => Ok(JsValue::String(self.parse_string()?)),
            Some(b't') => self.parse_literal("true", JsValue::Bool(true)),
            Some(b'f') => self.parse_literal("false", JsValue::Bool(false)),
            Some(b'n') => self.parse_literal("null", JsValue::Null),
            Some(_) => self.parse_number(),
            None => Err(self.error("内容意外结束")),
        }
    }

    fn parse_literal(&mut self, word: &str, value: JsValue) -> Result<JsValue, ParseError> {
        if self.source[self.offset..].starts_with(word) {
            self.offset += word.len();
            Ok(value)
        } else {
            Err(self.error("非法字面量"))
        }
    }

    fn parse_object(&mut self) -> Result<JsValue, ParseError> {
        self.expect(b'{')?;
        self.depth += 1;
        let mut object = JsObject::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.offset += 1;
            self.depth -= 1;
            return Ok(JsValue::Object(object));
        }
        loop {
            self.skip_whitespace();
            let key = self.parse_string()?;
            let key = key
                .to_utf8()
                .ok_or_else(|| self.error("键里不能有孤立代理"))?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.parse_value()?;
            // 重复键：后写覆盖先写，位置保持第一次出现的地方（与 V8 一致）
            object.set(key, value);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.offset += 1;
                }
                Some(b'}') => {
                    self.offset += 1;
                    break;
                }
                _ => return Err(self.error("对象里期待 `,` 或 `}`")),
            }
        }
        self.depth -= 1;
        Ok(JsValue::Object(object))
    }

    fn parse_array(&mut self) -> Result<JsValue, ParseError> {
        self.expect(b'[')?;
        self.depth += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.offset += 1;
            self.depth -= 1;
            return Ok(JsValue::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.parse_value()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.offset += 1;
                }
                Some(b']') => {
                    self.offset += 1;
                    break;
                }
                _ => return Err(self.error("数组里期待 `,` 或 `]`")),
            }
        }
        self.depth -= 1;
        Ok(JsValue::Array(items))
    }

    fn parse_string(&mut self) -> Result<JsString, ParseError> {
        self.expect(b'"')?;
        let mut units: Vec<u16> = Vec::new();
        loop {
            let byte = self.peek().ok_or_else(|| self.error("字符串没有结束"))?;
            match byte {
                b'"' => {
                    self.offset += 1;
                    break;
                }
                b'\\' => {
                    self.offset += 1;
                    let escape = self.peek().ok_or_else(|| self.error("转义不完整"))?;
                    self.offset += 1;
                    match escape {
                        b'"' => units.push(0x22),
                        b'\\' => units.push(0x5C),
                        b'/' => units.push(0x2F),
                        b'b' => units.push(0x08),
                        b'f' => units.push(0x0C),
                        b'n' => units.push(0x0A),
                        b'r' => units.push(0x0D),
                        b't' => units.push(0x09),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            // 原样入栈：成对的代理自然拼成一对，孤立代理也原样保留
                            units.push(code);
                        }
                        _ => return Err(self.error("非法转义")),
                    }
                }
                // 控制字符必须转义（JSON.parse 不接受裸的 U+0000..U+001F）
                0x00..=0x1F => return Err(self.error("字符串里有裸控制字符")),
                _ => {
                    // 非 ASCII：一整个 UTF-8 序列按码元展开
                    let rest = &self.source[self.offset..];
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or_else(|| self.error("字符串没有结束"))?;
                    let mut encoded = [0u16; 2];
                    units.extend_from_slice(ch.encode_utf16(&mut encoded));
                    self.offset += ch.len_utf8();
                }
            }
        }
        Ok(JsString::new(units))
    }

    fn parse_hex4(&mut self) -> Result<u16, ParseError> {
        if self.offset + 4 > self.text.len() {
            return Err(self.error("\\u 转义不完整"));
        }
        let slice = &self.source[self.offset..self.offset + 4];
        let code =
            u16::from_str_radix(slice, 16).map_err(|_| self.error("\\u 转义不是十六进制"))?;
        self.offset += 4;
        Ok(code)
    }

    fn parse_number(&mut self) -> Result<JsValue, ParseError> {
        let start = self.offset;
        if self.peek() == Some(b'-') {
            self.offset += 1;
        }
        match self.peek() {
            Some(b'0') => self.offset += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.offset += 1;
                }
            }
            _ => return Err(self.error("非法数字")),
        }
        if self.peek() == Some(b'.') {
            self.offset += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("小数点后必须有数字"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.offset += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.offset += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.offset += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("指数部分必须有数字"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.offset += 1;
            }
        }
        // Rust 的 f64 解析是正确舍入的（最短往返），与 V8 的 strtod 同口径
        let number: f64 = self.source[start..self.offset]
            .parse()
            .map_err(|_| self.error("非法数字"))?;
        Ok(JsValue::Number(number))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_formatted_like_javascript() {
        // 这几行是 Node 里 JSON.stringify 的原样输出（见 tests/json_parity.rs 的活体比对）
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (1e-7, "1e-7"),
            (1e-6, "0.000001"),
            (123.456, "123.456"),
            (100.0, "100"),
            (1.5e300, "1.5e+300"),
            (5e-324, "5e-324"),
            (0.1 + 0.2, "0.30000000000000004"),
            (f64::NAN, "null"),
            (f64::INFINITY, "null"),
        ] {
            assert_eq!(format_js_number(value), expected, "{value}");
        }
    }

    #[test]
    fn strings_escape_like_json_stringify() {
        let value = JsValue::string("引号\" 反斜杠\\ \u{0}\u{1}\u{8}\u{c}\n\r\t\u{1f}\u{7f} ");
        assert_eq!(
            value.stringify().as_deref(),
            Some("\"引号\\\" 反斜杠\\\\ \\u0000\\u0001\\b\\f\\n\\r\\t\\u001f\u{7f} \"")
        );
    }

    #[test]
    fn lone_surrogates_are_escaped_in_lowercase_hex() {
        let mut units = "a".encode_utf16().collect::<Vec<u16>>();
        units.push(0xD83D);
        let value = JsValue::String(JsString::new(units));
        assert_eq!(value.stringify().as_deref(), Some("\"a\\ud83d\""));

        let mut units = vec![0xDC00u16];
        units.extend("b".encode_utf16());
        assert_eq!(
            JsValue::String(JsString::new(units)).stringify().as_deref(),
            Some("\"\\udc00b\"")
        );
    }

    #[test]
    fn undefined_disappears_in_objects_and_becomes_null_in_arrays() {
        let mut object = JsObject::new();
        object.set("a", JsValue::Undefined);
        object.set("b", JsValue::number(1.0));
        assert_eq!(
            JsValue::Object(object).stringify().as_deref(),
            Some("{\"b\":1}")
        );
        assert_eq!(
            JsValue::Array(vec![JsValue::Undefined, JsValue::number(1.0)])
                .stringify()
                .as_deref(),
            Some("[null,1]")
        );
        assert_eq!(JsValue::Undefined.stringify(), None);
    }

    #[test]
    fn spread_keeps_the_position_of_an_overwritten_key() {
        let mut object = JsObject::new();
        object.set("type", JsValue::from("message"));
        object.set("id", JsValue::from("x"));
        // `{ ...base, type: "override" }`：键序不变，值被覆盖
        object.set("type", JsValue::from("override"));
        object.set("seq", JsValue::number(2.0));
        assert_eq!(
            JsValue::Object(object).stringify().as_deref(),
            Some("{\"type\":\"override\",\"id\":\"x\",\"seq\":2}")
        );
    }

    #[test]
    fn parser_round_trips_lone_surrogates_and_key_order() {
        let parsed = JsValue::parse("{\"b\":\"a\\ud83d\",\"a\":[1,2.5,null,true]}").unwrap();
        assert_eq!(
            parsed.stringify().as_deref(),
            Some("{\"b\":\"a\\ud83d\",\"a\":[1,2.5,null,true]}")
        );
        assert!(JsValue::parse("{\"a\":01}").is_err());
        assert!(JsValue::parse("{\"a\":1,}").is_err());
        assert!(JsValue::parse("").is_err());
    }

    #[test]
    fn slicing_counts_utf16_code_units() {
        let text = JsString::from("a\u{1F600}b");
        assert_eq!(text.len(), 4);
        // 切在代理对中间：留下孤立高位代理
        let cut = text.slice_to(2);
        assert_eq!(cut.units(), &[0x61, 0xD83D]);
        assert_eq!(cut.to_utf8(), None);
        assert_eq!(text.slice_to(3).to_utf8().as_deref(), Some("a\u{1F600}"));
    }
}
