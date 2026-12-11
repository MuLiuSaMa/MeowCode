//! 诊断的线上形状（对齐 `src/lsp/types.ts`）。
//!
//! 键序必须和 Node 的对象字面量一致：`file, line, column, severity, [code], message, [source]`。
//! 行/列在 Node 里是 JS number（可能是小数），所以这里用 f64 存、写出时按 JS 数字写法归一。

use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::js::js_number_value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

/// 语言服务诊断的统一形态：行/列均为 1-based，file 为绝对路径。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LspDiagnostic {
    pub file: String,
    pub line: f64,
    pub column: f64,
    pub severity: Severity,
    #[serde(default)]
    pub code: Option<String>,
    pub message: String,
    #[serde(default)]
    pub source: Option<String>,
}

impl LspDiagnostic {
    /// 线上 JSON（键序与 Node 一致，缺省字段直接不出现）。
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("file".to_owned(), Value::String(self.file.clone()));
        map.insert("line".to_owned(), js_number_value(self.line));
        map.insert("column".to_owned(), js_number_value(self.column));
        map.insert(
            "severity".to_owned(),
            Value::String(self.severity.as_str().to_owned()),
        );
        if let Some(code) = &self.code {
            map.insert("code".to_owned(), Value::String(code.clone()));
        }
        map.insert("message".to_owned(), Value::String(self.message.clone()));
        if let Some(source) = &self.source {
            map.insert("source".to_owned(), Value::String(source.clone()));
        }
        Value::Object(map)
    }
}

impl Serialize for LspDiagnostic {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

/// 一次诊断请求的结果（`LspDiagnosticsResult` / `DiagnoseOutput` 同形）。
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct LspDiagnosticsResult {
    #[serde(rename = "serverNames")]
    pub server_names: Vec<String>,
    pub diagnostics: Vec<LspDiagnostic>,
    #[serde(default)]
    pub unavailable: Option<String>,
}

impl LspDiagnosticsResult {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "serverNames".to_owned(),
            Value::Array(
                self.server_names
                    .iter()
                    .map(|name| Value::String(name.clone()))
                    .collect(),
            ),
        );
        map.insert(
            "diagnostics".to_owned(),
            Value::Array(
                self.diagnostics
                    .iter()
                    .map(LspDiagnostic::to_value)
                    .collect(),
            ),
        );
        if let Some(unavailable) = &self.unavailable {
            map.insert("unavailable".to_owned(), Value::String(unavailable.clone()));
        }
        Value::Object(map)
    }
}

impl Serialize for LspDiagnosticsResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

/// `class LspUnavailableError`：`name` 在 Node 里是 "LspUnavailableError"，manager 用
/// `instanceof` 判断要不要进失败冷却。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspUnavailableError {
    pub message: String,
}

impl LspUnavailableError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for LspUnavailableError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LspUnavailableError {}
