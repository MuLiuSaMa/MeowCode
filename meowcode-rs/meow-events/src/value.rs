//! `unknown` 载荷（`input` 等）的线上写法。
//!
//! 事件的 `input: unknown` 可以是任意 JSON 值。数字仍要按 JS 写法出去，
//! 对象键序要保持输入顺序（workspace 的 `preserve_order` 已经保证 `serde_json::Map`
//! 是插入序），所以这里包一层 `serde_json::Value` 并自己做序列化。

use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Number, Value};

use crate::number::JsNumber;

/// 任意 JSON 值，序列化时数字按 JS 写法、键序按插入顺序。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JsValue(Value);

impl JsValue {
    pub const fn new(value: Value) -> Self {
        Self(value)
    }

    pub fn value(&self) -> &Value {
        &self.0
    }

    pub fn into_value(self) -> Value {
        self.0
    }
}

impl From<Value> for JsValue {
    fn from(value: Value) -> Self {
        Self(value)
    }
}

impl From<&str> for JsValue {
    fn from(value: &str) -> Self {
        Self(Value::String(value.to_owned()))
    }
}

impl From<String> for JsValue {
    fn from(value: String) -> Self {
        Self(Value::String(value))
    }
}

impl From<bool> for JsValue {
    fn from(value: bool) -> Self {
        Self(Value::Bool(value))
    }
}

impl From<i64> for JsValue {
    fn from(value: i64) -> Self {
        Self(Value::from(value))
    }
}

impl From<f64> for JsValue {
    fn from(value: f64) -> Self {
        // Number::from_f64 对 NaN/Inf 返回 None；JSON 本来也表达不了它们，退回 null
        Self(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }
}

impl Serialize for JsValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        JsValueRef(&self.0).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for JsValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self)
    }
}

/// 借用版，避免为了递归序列化去克隆整棵子树。
struct JsValueRef<'a>(&'a Value);

impl Serialize for JsValueRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Null => serializer.serialize_unit(),
            Value::Bool(value) => serializer.serialize_bool(*value),
            Value::Number(number) => JsNumber::new(number_as_f64(number)).serialize(serializer),
            Value::String(value) => serializer.serialize_str(value),
            Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&JsValueRef(item))?;
                }
                seq.end()
            }
            Value::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, &JsValueRef(value))?;
                }
                map.end()
            }
        }
    }
}

/// JSON 数字在 Node 侧一律是 double；i64/u64 也按 double 舍入（与 JS 解析一致）。
fn number_as_f64(number: &Number) -> f64 {
    number.as_f64().unwrap_or(f64::NAN)
}
