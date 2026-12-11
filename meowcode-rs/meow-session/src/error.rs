//! 错误形状：与 Node 抛出的东西一一对应，契约测试按同一形状比对。
//!
//! Node 侧只有两类可比的错误：
//! - JS 异常（`Error` / `TypeError`），消息是固定的字符串，可以逐字对齐；
//! - libuv 的 IO 错误，带 `code`（`EEXIST` / `ENOENT`）。它的 `message` 里带绝对路径与系统调用
//!   名（`EEXIST: file already exists, open '...'`），两边临时目录不同，所以契约只比 `code`。

use std::io;

use crate::json::JsObject;
use crate::json::JsValue;

#[derive(Debug)]
pub enum SessionError {
    /// `Error: Session store is closed.`
    Closed,
    /// `Error: Session header is missing.`
    HeaderMissing,
    /// `Error: Invalid session file: <path>`
    InvalidSessionFile(String),
    /// `TypeError: <message>`（Node 里读 `null` 的属性、或对非字符串调 `.slice`）
    TypeError(String),
    /// libuv 的 IO 错误。
    Io {
        code: &'static str,
        source: io::Error,
    },
}

impl SessionError {
    pub fn io(source: io::Error) -> Self {
        SessionError::Io {
            code: io_code(&source),
            source,
        }
    }

    /// 契约里用的错误形状：`{"name":"Error","message":"..."}` 或 `{"code":"EEXIST"}`。
    pub fn contract(&self) -> JsValue {
        let mut object = JsObject::new();
        match self {
            SessionError::Closed => {
                object.set("name", JsValue::from("Error"));
                object.set("message", JsValue::from("Session store is closed."));
            }
            SessionError::HeaderMissing => {
                object.set("name", JsValue::from("Error"));
                object.set("message", JsValue::from("Session header is missing."));
            }
            SessionError::InvalidSessionFile(path) => {
                object.set("name", JsValue::from("Error"));
                object.set(
                    "message",
                    JsValue::from(format!("Invalid session file: {path}")),
                );
            }
            SessionError::TypeError(message) => {
                object.set("name", JsValue::from("TypeError"));
                object.set("message", JsValue::from(message.clone()));
            }
            SessionError::Io { code, .. } => {
                object.set("code", JsValue::from(*code));
            }
        }
        JsValue::Object(object)
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Closed => formatter.write_str("Session store is closed."),
            SessionError::HeaderMissing => formatter.write_str("Session header is missing."),
            SessionError::InvalidSessionFile(path) => {
                write!(formatter, "Invalid session file: {path}")
            }
            SessionError::TypeError(message) => write!(formatter, "TypeError: {message}"),
            SessionError::Io { code, source } => write!(formatter, "{code}: {source}"),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SessionError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// 把 `std::io::Error` 映射成 libuv 的 `code`。只覆盖写路径会真的碰到的几种。
pub fn io_code(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::AlreadyExists => "EEXIST",
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::IsADirectory => "EISDIR",
        io::ErrorKind::NotADirectory => "ENOTDIR",
        _ => match error.raw_os_error() {
            // Windows 上被别的进程占着文件：Node 报 EBUSY / EPERM
            Some(32) => "EBUSY",
            Some(5) => "EPERM",
            _ => "UNKNOWN",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_shape_matches_what_node_throws() {
        assert_eq!(
            SessionError::Closed.contract().stringify().as_deref(),
            Some("{\"name\":\"Error\",\"message\":\"Session store is closed.\"}")
        );
        assert_eq!(
            SessionError::TypeError("Cannot read properties of null (reading 'callId')".into())
                .contract()
                .stringify()
                .as_deref(),
            Some(
                "{\"name\":\"TypeError\",\"message\":\"Cannot read properties of null (reading 'callId')\"}"
            )
        );
        let exists = io::Error::from(io::ErrorKind::AlreadyExists);
        assert_eq!(
            SessionError::io(exists).contract().stringify().as_deref(),
            Some("{\"code\":\"EEXIST\"}")
        );
    }
}
