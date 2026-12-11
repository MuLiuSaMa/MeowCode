//! 工具结果的 JSON 形状。
//!
//! Node 侧每个 case 各自手写对象字面量，**键序本身就是契约**：`git` / `session_search` /
//! `web_*` 写 `{ ok, output }`，`memory_*` 的成功路径与 `update_plan`、以及 `executeTool`
//! 最外层 catch 写 `{ output, ok }`。serde 按声明序输出，一个结构体满足不了两种顺序，
//! 所以顺序跟着结果走（不进 JSON），序列化时再按它拼。

use serde_json::{Map, Value};

/// 键序：`{ ok, output, ... }` 还是 `{ output, ok }`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOrder {
    /// `{ ok, output, truncated?, spilled?, usage? }`（git / session_search / web_* / memory 的报错）
    OkFirst,
    /// `{ output, ok }`（memory 的成功路径、update_plan、executeTool 的最外层 catch）
    OutputFirst,
}

/// `ToolResult`（`src/agent/types.ts`）在本批工具里实际用到的字段。
///
/// `images` / `documents` / `videos` / `sandboxDenial` / `spillText` 只有别的工具会带，
/// 这里不带：多带一个键就会让逐字节比对失败。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub output: String,
    pub ok: bool,
    /// 内容被省略（已落盘或明确提示）
    pub truncated: Option<bool>,
    /// 完整内容已落盘的相对路径
    pub spilled: Option<String>,
    /// 工具内部旁路模型请求的用量（provider-native 联网搜索）
    pub usage: Option<Value>,
    order: KeyOrder,
}

impl ToolResult {
    fn new(output: impl Into<String>, ok: bool, order: KeyOrder) -> Self {
        Self {
            output: output.into(),
            ok,
            truncated: None,
            spilled: None,
            usage: None,
            order,
        }
    }

    /// `{ ok, output }` 起头。
    pub fn ok_first(output: impl Into<String>, ok: bool) -> Self {
        Self::new(output, ok, KeyOrder::OkFirst)
    }

    /// `{ output, ok }` 起头。
    pub fn output_first(output: impl Into<String>, ok: bool) -> Self {
        Self::new(output, ok, KeyOrder::OutputFirst)
    }

    pub fn with_truncated(mut self, truncated: bool) -> Self {
        self.truncated = truncated.then_some(true);
        self
    }

    pub fn with_spilled(mut self, spilled: Option<String>) -> Self {
        self.spilled = spilled;
        self
    }

    pub fn with_usage(mut self, usage: Option<Value>) -> Self {
        self.usage = usage;
        self
    }

    pub fn order(&self) -> KeyOrder {
        self.order
    }

    /// 按 Node 的对象字面量顺序拼出 JSON；可选字段缺省时整个键不出现
    /// （对应 Node 的 `...(cond ? { key } : {})`）。
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        let push_optional = |map: &mut Map<String, Value>| {
            if let Some(truncated) = self.truncated {
                map.insert("truncated".to_owned(), Value::Bool(truncated));
            }
            if let Some(spilled) = &self.spilled {
                map.insert("spilled".to_owned(), Value::String(spilled.clone()));
            }
            if let Some(usage) = &self.usage {
                map.insert("usage".to_owned(), usage.clone());
            }
        };
        match self.order {
            KeyOrder::OkFirst => {
                map.insert("ok".to_owned(), Value::Bool(self.ok));
                map.insert("output".to_owned(), Value::String(self.output.clone()));
                push_optional(&mut map);
            }
            KeyOrder::OutputFirst => {
                map.insert("output".to_owned(), Value::String(self.output.clone()));
                map.insert("ok".to_owned(), Value::Bool(self.ok));
                push_optional(&mut map);
            }
        }
        Value::Object(map)
    }
}
