//! `ToolResult`：键序就是契约。
//!
//! Node 的对象字面量按插入序输出，而不同构造点的顺序并不一样——
//! `textFileProblem` 是 `{ output, ok }`，图片附件是 `{ ok, output, images }`，
//! `glob` / `grep` 又是 `{ ...result, output, truncated, spilled }`（`output` 被覆盖但位置不变）。
//! 所以这里直接用 `serde_json::Map`（workspace 开了 `preserve_order`）按插入序存，
//! 序列化出来的字符串才能与 `JSON.stringify` 逐字节一致。

use serde_json::{Map, Value};

/// `read_file` 实际返回的行区间（1-based，含端点）与文件总行数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReadRange {
    pub start: f64,
    pub end: f64,
    pub total: f64,
}

/// `read_many` 每个文件的区间。
#[derive(Debug, Clone, PartialEq)]
pub struct ReadRangeEntry {
    pub path: String,
    pub start: f64,
    pub end: f64,
    pub total: f64,
}

/// 图片附件（base64 数据 + MIME）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolImage {
    pub data: String,
    pub mime_type: String,
}

/// 把 JS 数值放进 JSON 树：整数就是整数（`3` 而不是 `3.0`），否则按 f64。
pub fn number_value(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9.007_199_254_740_992e15 {
        Value::from(value as i64)
    } else {
        meow_context::js::number_value(value)
    }
}

impl ReadRange {
    pub fn to_value(self) -> Value {
        let mut map = Map::new();
        map.insert("start".to_owned(), number_value(self.start));
        map.insert("end".to_owned(), number_value(self.end));
        map.insert("total".to_owned(), number_value(self.total));
        Value::Object(map)
    }

    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        Some(Self {
            start: object.get("start")?.as_f64()?,
            end: object.get("end")?.as_f64()?,
            total: object.get("total")?.as_f64()?,
        })
    }
}

impl ReadRangeEntry {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("path".to_owned(), Value::String(self.path.clone()));
        map.insert("start".to_owned(), number_value(self.start));
        map.insert("end".to_owned(), number_value(self.end));
        map.insert("total".to_owned(), number_value(self.total));
        Value::Object(map)
    }

    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        Some(Self {
            path: object.get("path")?.as_str()?.to_owned(),
            start: object.get("start")?.as_f64()?,
            end: object.get("end")?.as_f64()?,
            total: object.get("total")?.as_f64()?,
        })
    }
}

impl ToolImage {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("data".to_owned(), Value::String(self.data.clone()));
        map.insert("mimeType".to_owned(), Value::String(self.mime_type.clone()));
        Value::Object(map)
    }
}

/// 工具结果。`map` 的插入序即 `JSON.stringify` 的键序。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolResult {
    map: Map<String, Value>,
}

impl ToolResult {
    pub fn new() -> Self {
        Self::default()
    }

    /// `{ output, ok }`：`list_dir` / `textFileProblem` / `searchGlob` 的形状。
    pub fn output_ok(output: impl Into<String>, ok: bool) -> Self {
        let mut map = Map::new();
        map.insert("output".to_owned(), Value::String(output.into()));
        map.insert("ok".to_owned(), Value::Bool(ok));
        Self { map }
    }

    /// `{ ok, output }`：图片分支与 `read_many` 的形状。
    pub fn ok_output(output: impl Into<String>, ok: bool) -> Self {
        let mut map = Map::new();
        map.insert("ok".to_owned(), Value::Bool(ok));
        map.insert("output".to_owned(), Value::String(output.into()));
        Self { map }
    }

    /// 覆盖已有键时保持原位置（与 JS 的属性赋值一致），新键追加在末尾。
    pub fn set(&mut self, key: &str, value: Value) -> &mut Self {
        self.map.insert(key.to_owned(), value);
        self
    }

    /// 仅当 `Some` 时才写键（对应 Node 的 `...(x ? { k: v } : {})`）。
    pub fn set_opt(&mut self, key: &str, value: Option<Value>) -> &mut Self {
        if let Some(value) = value {
            self.map.insert(key.to_owned(), value);
        }
        self
    }

    pub fn with_output(mut self, output: impl Into<String>) -> Self {
        self.map
            .insert("output".to_owned(), Value::String(output.into()));
        self
    }

    pub fn with_read_range(mut self, range: ReadRange) -> Self {
        self.set("readRange", range.to_value());
        self
    }

    pub fn with_read_ranges(mut self, ranges: Vec<ReadRangeEntry>) -> Self {
        self.set(
            "readRanges",
            Value::Array(ranges.iter().map(ReadRangeEntry::to_value).collect()),
        );
        self
    }

    pub fn with_images(mut self, images: Vec<ToolImage>) -> Self {
        self.set(
            "images",
            Value::Array(images.iter().map(ToolImage::to_value).collect()),
        );
        self
    }

    pub fn as_map(&self) -> &Map<String, Value> {
        &self.map
    }

    /// `JSON.stringify(result)`：契约比对的就是这个字符串。
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.map.clone())).expect("ToolResult 必须能序列化")
    }

    pub fn output(&self) -> &str {
        self.map
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn ok(&self) -> bool {
        self.map.get("ok").and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn truncated(&self) -> Option<bool> {
        self.map.get("truncated").and_then(Value::as_bool)
    }

    pub fn spilled(&self) -> Option<&str> {
        self.map.get("spilled").and_then(Value::as_str)
    }

    pub fn spill_text(&self) -> Option<&str> {
        self.map.get("spillText").and_then(Value::as_str)
    }

    pub fn read_range(&self) -> Option<ReadRange> {
        self.map.get("readRange").and_then(ReadRange::from_value)
    }

    pub fn read_ranges(&self) -> Option<Vec<ReadRangeEntry>> {
        self.map
            .get("readRanges")?
            .as_array()?
            .iter()
            .map(ReadRangeEntry::from_value)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_order_is_insertion_order() {
        let result = ToolResult::output_ok("hi", true);
        assert_eq!(result.to_json_string(), r#"{"output":"hi","ok":true}"#);
        let result = ToolResult::ok_output("hi", true);
        assert_eq!(result.to_json_string(), r#"{"ok":true,"output":"hi"}"#);
    }

    #[test]
    fn overwriting_a_key_keeps_its_position() {
        let mut result = ToolResult::output_ok("a", true);
        result.set("spillText", Value::String("full".to_owned()));
        result.set("output", Value::String("b".to_owned()));
        result.set("truncated", Value::Bool(true));
        assert_eq!(
            result.to_json_string(),
            r#"{"output":"b","ok":true,"spillText":"full","truncated":true}"#
        );
    }

    #[test]
    fn integral_numbers_serialize_without_a_fraction() {
        let result = ToolResult::output_ok("x", true).with_read_range(ReadRange {
            start: 1.0,
            end: 3.0,
            total: 10.0,
        });
        assert_eq!(
            result.to_json_string(),
            r#"{"output":"x","ok":true,"readRange":{"start":1,"end":3,"total":10}}"#
        );
    }
}
