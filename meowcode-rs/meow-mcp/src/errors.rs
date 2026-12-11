//! 错误形状与「需要授权」判定。
//!
//! 对齐 `src/plugins/mcp.ts` 的 `isUnauthorizedError` / `McpAuthRequiredError`，以及 SDK 的
//! `McpError`（`MCP error <code>: <message>`）与 `StreamableHTTPError`（`Streamable HTTP error: <message>`）。
//!
//! 这里刻意把错误建模成「JS 形状」（构造器名 + `code` + `message`），因为
//! `isUnauthorizedError` 读的就是这三个字段；Rust 自己的错误类型只要能投影成这个形状即可。

use std::fmt;

use serde_json::Value;

use crate::js::is_truthy;

/// `ErrorCode.ConnectionClosed`
pub const ERROR_CODE_CONNECTION_CLOSED: i64 = -32000;
/// `ErrorCode.RequestTimeout`
pub const ERROR_CODE_REQUEST_TIMEOUT: i64 = -32001;
/// `ErrorCode.ParseError`
pub const ERROR_CODE_PARSE: i64 = -32700;
/// `ErrorCode.InvalidRequest`
pub const ERROR_CODE_INVALID_REQUEST: i64 = -32600;
/// `ErrorCode.MethodNotFound`
pub const ERROR_CODE_METHOD_NOT_FOUND: i64 = -32601;
/// `ErrorCode.InvalidParams`
pub const ERROR_CODE_INVALID_PARAMS: i64 = -32602;
/// `ErrorCode.InternalError`
pub const ERROR_CODE_INTERNAL: i64 = -32603;

/// SDK 支持的协议版本（`SUPPORTED_PROTOCOL_VERSIONS`）。
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

/// 客户端握手时声明的协议版本（`LATEST_PROTOCOL_VERSION`）。
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// `McpAuthRequiredError`：远程 server 回了 401，等用户点「授权」。
///
/// 单独成类型是为了让 `McpManager` 标 `needs_auth` 而不是 `failed`——它不是故障。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpAuthRequiredError {
    pub server_name: String,
}

impl McpAuthRequiredError {
    /// 类名（JS 的 `error.constructor.name`）。
    pub const CONSTRUCTOR_NAME: &'static str = "McpAuthRequiredError";

    pub fn new(server_name: impl Into<String>) -> Self {
        Self {
            server_name: server_name.into(),
        }
    }

    /// `MCP server "<name>" requires authorization`
    pub fn message(&self) -> String {
        format!("MCP server \"{}\" requires authorization", self.server_name)
    }
}

/// 迁移范围内的失败原因。每一种都能投影回 Node 的某个错误类。
#[derive(Debug, Clone, PartialEq)]
pub enum McpFailure {
    /// SDK 的 `McpError`：`MCP error <code>: <message>`。
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    /// 普通 `Error`（含 SDK 之外的 `new Error(...)`）。
    Plain { name: String, message: String },
    /// `StreamableHTTPError`：`Streamable HTTP error: <message>`，`code` 是 HTTP 状态码。
    Http { code: i64, message: String },
    /// SDK 的 `UnauthorizedError`（`message` 可缺省）。
    Unauthorized { message: Option<String> },
    /// 401 → 需要用户授权。
    AuthRequired { server_name: String },
    /// JSON-RPC 结果不满足 schema（Node 侧是 zod 的报错文案，这里是 Rust 自己的描述）。
    InvalidResult { message: String },
}

impl McpFailure {
    pub fn plain(message: impl Into<String>) -> Self {
        Self::Plain {
            name: "Error".to_owned(),
            message: message.into(),
        }
    }

    pub fn rpc(code: i64, message: impl Into<String>) -> Self {
        Self::Rpc {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// `error.message`（`McpManager` 的各种失败文案都拼它）。
    pub fn message(&self) -> String {
        match self {
            Self::Rpc { code, message, .. } => format!("MCP error {code}: {message}"),
            Self::Plain { message, .. } => message.clone(),
            Self::Http { message, .. } => format!("Streamable HTTP error: {message}"),
            Self::Unauthorized { message } => message.clone().unwrap_or_default(),
            Self::AuthRequired { server_name } => {
                McpAuthRequiredError::new(server_name.clone()).message()
            }
            Self::InvalidResult { message } => message.clone(),
        }
    }

    /// `error.constructor.name`
    pub fn constructor_name(&self) -> &str {
        match self {
            Self::Rpc { .. } => "McpError",
            Self::Plain { name, .. } => name,
            Self::Http { .. } => "StreamableHTTPError",
            Self::Unauthorized { .. } => "UnauthorizedError",
            Self::AuthRequired { .. } => McpAuthRequiredError::CONSTRUCTOR_NAME,
            Self::InvalidResult { .. } => "ZodError",
        }
    }

    /// `error.code`（只有 `McpError` / `StreamableHTTPError` 有）。
    pub fn code(&self) -> Option<Value> {
        match self {
            Self::Rpc { code, .. } | Self::Http { code, .. } => Some(Value::Number((*code).into())),
            _ => None,
        }
    }

    /// 投影成 `isUnauthorizedError` 读的三个字段。
    pub fn to_probe(&self) -> ErrorProbe {
        ErrorProbe {
            constructor_name: Some(self.constructor_name().to_owned()),
            code: self.code(),
            message: self.message(),
        }
    }

    pub fn is_auth_required(&self) -> bool {
        matches!(self, Self::AuthRequired { .. })
    }
}

impl fmt::Display for McpFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message())
    }
}

impl std::error::Error for McpFailure {}

/// `isUnauthorizedError` 读的三字段（`constructor.name` / `code` / `message`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorProbe {
    pub constructor_name: Option<String>,
    pub code: Option<Value>,
    /// `error instanceof Error ? error.message : String(error)`
    pub message: String,
}

/// 契约用例里的探针描述：要么是「某个 Error 子类的实例」，要么是普通 JS 值。
///
/// JSON 形状：`{ "kind": "error", "constructor": "...", "code"?: ..., "message": "..." }`
/// 或 `{ "kind": "value", "value": <任意 JSON> }`。
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeSpec {
    pub kind: String,
    pub constructor: Option<String>,
    pub code: Option<Value>,
    pub message: Option<String>,
    pub value: Option<Value>,
}

impl ProbeSpec {
    pub fn from_json(value: &Value) -> Self {
        Self {
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("value")
                .to_owned(),
            constructor: value
                .get("constructor")
                .and_then(Value::as_str)
                .map(str::to_owned),
            code: value.get("code").cloned(),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
            value: value.get("value").cloned(),
        }
    }

    /// 复刻 Node 侧 `buildProbe` 造出来的对象；假值返回 `None`（`!error` 直接 false）。
    pub fn to_probe(&self) -> Option<ErrorProbe> {
        if self.kind == "error" {
            return Some(ErrorProbe {
                constructor_name: self.constructor.clone(),
                code: self.code.clone(),
                message: self.message.clone().unwrap_or_default(),
            });
        }
        let value = self.value.clone().unwrap_or(Value::Null);
        if !is_truthy(&value) {
            return None;
        }
        Some(ErrorProbe {
            constructor_name: Some(js_constructor_name(&value).to_owned()),
            code: value.get("code").cloned(),
            message: js_string_of_error(&value),
        })
    }
}

/// 普通 JS 值的构造器名（`"x".constructor.name === "String"`）。
fn js_constructor_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "Object",
        Value::Bool(_) => "Boolean",
        Value::Number(_) => "Number",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Object",
    }
}

/// `error instanceof Error ? error.message : String(error)`。
///
/// JSON 形状看不出「是不是 Error 实例」：只有真 Error 才读 `message` 字段，
/// 普通对象走 `String(value)` = `[object Object]`。契约里的普通对象一律按后者处理。
fn js_string_of_error(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => {
            crate::js::js_number_to_string(number.as_f64().unwrap_or(f64::NAN))
        }
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Array(_) | Value::Object(_) => crate::js::js_to_string(value),
        Value::Null => "null".to_owned(),
    }
}

/// `/\b401\b|unauthorized/i`：`\b` 是 `\w = [A-Za-z0-9_]` 的词边界。
fn message_looks_unauthorized(message: &str) -> bool {
    let lower = message.to_lowercase();
    if lower.contains("unauthorized") {
        return true;
    }
    let chars: Vec<char> = lower.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        if *ch != '4' || chars.get(index + 1) != Some(&'0') || chars.get(index + 2) != Some(&'1') {
            continue;
        }
        let before_ok = index == 0 || !is_word_char(chars[index - 1]);
        let after_ok = !chars.get(index + 3).is_some_and(|next| is_word_char(*next));
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// `isUnauthorizedError(error)`。
///
/// 判定顺序与 Node 一致：构造器名是 `UnauthorizedError` → `code === 401` →
/// 文案命中 `/\b401\b|unauthorized/i`。
pub fn is_unauthorized_error(error: &ErrorProbe) -> bool {
    if error.constructor_name.as_deref() == Some("UnauthorizedError") {
        return true;
    }
    if error
        .code
        .as_ref()
        .and_then(Value::as_f64)
        .is_some_and(|code| code == 401.0)
    {
        return true;
    }
    message_looks_unauthorized(&error.message)
}

/// 带 `!error` 假值短路的完整判定（契约用例走这条）。
pub fn is_unauthorized_probe(spec: &ProbeSpec) -> bool {
    spec.to_probe().as_ref().is_some_and(is_unauthorized_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn auth_required_error_text() {
        let error = McpAuthRequiredError::new("demo");
        assert_eq!(
            error.message(),
            "MCP server \"demo\" requires authorization"
        );
    }

    #[test]
    fn failure_messages_follow_the_sdk_shapes() {
        assert_eq!(
            McpFailure::rpc(-32001, "Request timed out").message(),
            "MCP error -32001: Request timed out"
        );
        assert_eq!(
            McpFailure::Http {
                code: 401,
                message: "Error POSTing to endpoint: nope".to_owned()
            }
            .message(),
            "Streamable HTTP error: Error POSTing to endpoint: nope"
        );
        assert_eq!(McpFailure::plain("boom").message(), "boom");
    }

    #[test]
    fn unauthorized_detection_covers_the_three_branches() {
        // 构造器名
        assert!(is_unauthorized_error(&ErrorProbe {
            constructor_name: Some("UnauthorizedError".to_owned()),
            code: None,
            message: String::new(),
        }));
        // code === 401
        assert!(is_unauthorized_error(&ErrorProbe {
            constructor_name: Some("StreamableHTTPError".to_owned()),
            code: Some(json!(401)),
            message: "Streamable HTTP error: Error POSTing to endpoint: {}".to_owned(),
        }));
        // 文案
        assert!(is_unauthorized_error(&ErrorProbe {
            constructor_name: Some("Error".to_owned()),
            code: None,
            message: "server said 401".to_owned(),
        }));
        assert!(is_unauthorized_error(&ErrorProbe {
            constructor_name: Some("Error".to_owned()),
            code: None,
            message: "Unauthorized".to_owned(),
        }));
        // 不误伤
        assert!(!is_unauthorized_error(&ErrorProbe {
            constructor_name: Some("Error".to_owned()),
            code: Some(json!(403)),
            message: "forbidden 4011".to_owned(),
        }));
    }

    #[test]
    fn falsy_probes_are_never_unauthorized() {
        for value in [json!(null), json!(false), json!(0), json!("")] {
            let spec = ProbeSpec::from_json(&json!({ "kind": "value", "value": value }));
            assert!(!is_unauthorized_probe(&spec));
        }
    }

    #[test]
    fn plain_values_use_their_constructor_and_string_form() {
        // 字符串 "UnauthorizedError"：构造器是 String，但文案命中正则
        let spec = ProbeSpec::from_json(&json!({ "kind": "value", "value": "UnauthorizedError" }));
        assert!(is_unauthorized_probe(&spec));
        // 普通对象 `{ code: 401 }`：`constructor.name` 是 Object，但 `code === 401` 命中
        let spec = ProbeSpec::from_json(&json!({ "kind": "value", "value": { "code": 401 } }));
        assert!(is_unauthorized_probe(&spec));
        // 没有 code 的普通对象：String(value) = "[object Object]"，不命中
        let spec = ProbeSpec::from_json(&json!({ "kind": "value", "value": { "a": 1 } }));
        assert!(!is_unauthorized_probe(&spec));
        // 数字 401：`String(401)` 命中 `\b401\b`
        let spec = ProbeSpec::from_json(&json!({ "kind": "value", "value": 401 }));
        assert!(is_unauthorized_probe(&spec));
    }
}
