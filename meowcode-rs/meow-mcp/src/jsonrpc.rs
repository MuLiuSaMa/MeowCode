//! JSON-RPC 2.0 消息的构造与严格分类。
//!
//! 分类口径照 SDK 的 `isJSONRPCRequest` / `isJSONRPCNotification` / `isJSONRPCResultResponse` /
//! `isJSONRPCErrorResponse`（都是 `.strict()` 的 zod 对象）：**多一个键就不认**。
//! 这一点是可观测的——多带一个键的响应在 Node 里会走 `Unknown message type` 分支，
//! 请求只能等到超时；Rust 若宽松接受就会提前返回，两边结果不同。
//!
//! 出站消息的键序也照 Node 的对象展开写：`{ ...request, jsonrpc: "2.0", id }`，
//! 即 `method` → `params`（有才写）→ `jsonrpc` → `id`。

use serde_json::{Map, Value};

use crate::js::is_integer_number;

/// `JSONRPC_VERSION`
pub const JSONRPC_VERSION: &str = "2.0";

/// 入站消息的分类结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Result {
        id: Value,
        result: Value,
    },
    Error {
        id: Option<Value>,
        code: i64,
        message: String,
        data: Option<Value>,
    },
    /// 四种都不是（`.strict()` 没通过）：Node 侧打一条 `Unknown message type` 然后什么都不做。
    Unknown,
}

/// `RequestIdSchema = z.union([z.string(), z.number().int()])`
fn is_request_id(value: &Value) -> bool {
    value.is_string() || is_integer_number(value)
}

/// 键集合必须**恰好**是给定的这些（`.strict()`）。
fn has_exact_keys(message: &Map<String, Value>, allowed: &[&str], required: &[&str]) -> bool {
    message.keys().all(|key| allowed.contains(&key.as_str()))
        && required.iter().all(|key| message.contains_key(*key))
}

/// 把一条入站消息分类。
pub fn classify(message: &Value) -> Incoming {
    let Some(object) = message.as_object() else {
        return Incoming::Unknown;
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
        return Incoming::Unknown;
    }

    // 结果响应：{ jsonrpc, id, result }
    if has_exact_keys(
        object,
        &["jsonrpc", "id", "result"],
        &["jsonrpc", "id", "result"],
    ) && object.get("id").is_some_and(is_request_id)
        && object.get("result").is_some_and(Value::is_object)
    {
        return Incoming::Result {
            id: object["id"].clone(),
            result: object["result"].clone(),
        };
    }

    // 错误响应：{ jsonrpc, id?, error }
    if has_exact_keys(object, &["jsonrpc", "id", "error"], &["jsonrpc", "error"])
        && object.get("id").is_none_or(is_request_id)
    {
        if let Some(error) = object.get("error").and_then(Value::as_object) {
            let code = error.get("code").filter(|code| is_integer_number(code));
            let message = error.get("message").and_then(Value::as_str);
            if let (Some(code), Some(message)) = (code, message) {
                return Incoming::Error {
                    id: object.get("id").cloned(),
                    code: code.as_i64().unwrap_or_default(),
                    message: message.to_owned(),
                    data: error.get("data").cloned(),
                };
            }
        }
        return Incoming::Unknown;
    }

    // 请求：{ jsonrpc, id, method, params? }
    if has_exact_keys(
        object,
        &["jsonrpc", "id", "method", "params"],
        &["jsonrpc", "id", "method"],
    ) && object.get("id").is_some_and(is_request_id)
        && object.get("method").is_some_and(Value::is_string)
        && object.get("params").is_none_or(Value::is_object)
    {
        return Incoming::Request {
            id: object["id"].clone(),
            method: object["method"].as_str().unwrap_or_default().to_owned(),
            params: object.get("params").cloned(),
        };
    }

    // 通知：{ jsonrpc, method, params? }
    if has_exact_keys(
        object,
        &["jsonrpc", "method", "params"],
        &["jsonrpc", "method"],
    ) && object.get("method").is_some_and(Value::is_string)
        && object.get("params").is_none_or(Value::is_object)
    {
        return Incoming::Notification {
            method: object["method"].as_str().unwrap_or_default().to_owned(),
            params: object.get("params").cloned(),
        };
    }

    Incoming::Unknown
}

/// `{ ...request, jsonrpc: "2.0", id }`
pub fn request_message(method: &str, params: Option<Value>, id: i64) -> Value {
    let mut out = Map::new();
    out.insert("method".to_owned(), Value::String(method.to_owned()));
    if let Some(params) = params {
        out.insert("params".to_owned(), params);
    }
    out.insert(
        "jsonrpc".to_owned(),
        Value::String(JSONRPC_VERSION.to_owned()),
    );
    out.insert("id".to_owned(), Value::from(id));
    Value::Object(out)
}

/// `{ ...notification, jsonrpc: "2.0" }`
pub fn notification_message(method: &str, params: Option<Value>) -> Value {
    let mut out = Map::new();
    out.insert("method".to_owned(), Value::String(method.to_owned()));
    if let Some(params) = params {
        out.insert("params".to_owned(), params);
    }
    out.insert(
        "jsonrpc".to_owned(),
        Value::String(JSONRPC_VERSION.to_owned()),
    );
    Value::Object(out)
}

/// 取消通知（SDK 的 `cancel`）：`{ jsonrpc, method, params: { requestId, reason } }`。
pub fn cancelled_notification(request_id: i64, reason: &str) -> Value {
    let mut params = Map::new();
    params.insert("requestId".to_owned(), Value::from(request_id));
    params.insert("reason".to_owned(), Value::String(reason.to_owned()));
    let mut out = Map::new();
    out.insert(
        "jsonrpc".to_owned(),
        Value::String(JSONRPC_VERSION.to_owned()),
    );
    out.insert(
        "method".to_owned(),
        Value::String("notifications/cancelled".to_owned()),
    );
    out.insert("params".to_owned(), Value::Object(params));
    Value::Object(out)
}

/// 对 server→client 请求的成功应答：`{ result, jsonrpc, id }`。
pub fn result_response(id: &Value, result: Value) -> Value {
    let mut out = Map::new();
    out.insert("result".to_owned(), result);
    out.insert(
        "jsonrpc".to_owned(),
        Value::String(JSONRPC_VERSION.to_owned()),
    );
    out.insert("id".to_owned(), id.clone());
    Value::Object(out)
}

/// 对 server→client 请求的错误应答：`{ jsonrpc, id, error: { code, message } }`。
pub fn error_response(id: &Value, code: i64, message: &str) -> Value {
    let mut error = Map::new();
    error.insert("code".to_owned(), Value::from(code));
    error.insert("message".to_owned(), Value::String(message.to_owned()));
    let mut out = Map::new();
    out.insert(
        "jsonrpc".to_owned(),
        Value::String(JSONRPC_VERSION.to_owned()),
    );
    out.insert("id".to_owned(), id.clone());
    out.insert("error".to_owned(), Value::Object(error));
    Value::Object(out)
}

/// `Number(response.id)`：字符串 id 会变 NaN（找不到处理器）。
pub fn numeric_id(id: &Value) -> Option<i64> {
    id.as_i64().or_else(|| {
        id.as_f64()
            .and_then(|value| (value.fract() == 0.0).then_some(value as i64))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_key_order_is_method_params_jsonrpc_id() {
        assert_eq!(
            serde_json::to_string(&request_message("tools/list", None, 1)).expect("可序列化"),
            r#"{"method":"tools/list","jsonrpc":"2.0","id":1}"#
        );
        assert_eq!(
            serde_json::to_string(&request_message(
                "resources/read",
                Some(json!({ "uri": "x" })),
                2
            ))
            .expect("可序列化"),
            r#"{"method":"resources/read","params":{"uri":"x"},"jsonrpc":"2.0","id":2}"#
        );
    }

    #[test]
    fn classification_is_strict() {
        assert!(matches!(
            classify(&json!({ "jsonrpc": "2.0", "id": 1, "result": {} })),
            Incoming::Result { .. }
        ));
        assert!(matches!(
            classify(&json!({ "jsonrpc": "2.0", "id": 1, "result": {}, "extra": 1 })),
            Incoming::Unknown
        ));
        assert!(matches!(
            classify(&json!({ "jsonrpc": "2.0", "id": 1, "result": [] })),
            Incoming::Unknown
        ));
        assert!(matches!(
            classify(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })),
            Incoming::Request { .. }
        ));
        assert!(matches!(
            classify(&json!({ "jsonrpc": "2.0", "method": "notifications/x" })),
            Incoming::Notification { .. }
        ));
        assert!(matches!(
            classify(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32601, "message": "Method not found" }
            })),
            Incoming::Error { .. }
        ));
        // id 可以缺省（错误响应）
        assert!(matches!(
            classify(&json!({
                "jsonrpc": "2.0",
                "error": { "code": -32700, "message": "Parse error" }
            })),
            Incoming::Error { .. }
        ));
        // 小数 id 不是 RequestId
        assert!(matches!(
            classify(&json!({ "jsonrpc": "2.0", "id": 1.5, "result": {} })),
            Incoming::Unknown
        ));
        assert_eq!(classify(&json!("x")), Incoming::Unknown);
    }

    #[test]
    fn cancelled_notification_shape() {
        assert_eq!(
            serde_json::to_string(&cancelled_notification(3, "McpError: MCP error -32001"))
                .expect("可序列化"),
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3,"reason":"McpError: MCP error -32001"}}"#
        );
    }
}
