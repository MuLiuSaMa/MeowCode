//! MCP 客户端：JSON-RPC 请求 / 响应配对、握手、超时、取消与结果校验。
//!
//! 对齐 SDK `Client` + `Protocol` 的可观测行为：
//!
//! - 握手：先 `initialize`（id 从 0 开始），`params` 固定为
//!   `{ protocolVersion, capabilities: {}, clientInfo: { name, version } }`；
//!   server 回的 `protocolVersion` 不在支持列表里 → `Server's protocol version is not supported: <v>`；
//!   成功后记下 capabilities、`transport.setProtocolVersion(...)`，再发 `notifications/initialized`；
//!   任何一步失败都会把连接关掉再抛。
//! - 请求 id：整数，从 0 自增（initialize 占 0）。
//! - 超时：默认 60s；到期发 `notifications/cancelled`（reason 是 `String(error)`），
//!   并以 `MCP error -32001: Request timed out` 失败。
//! - 连接断开：先回调 `onclose`，再把在途请求全部以 `MCP error -32000: Connection closed` 失败。
//! - server→client 请求：`ping` 自动回 `{}`，其余回 `-32601 Method not found`。
//!
//! 结果校验只覆盖「Node 会因此拒绝」的结构性要求；zod 的报错文案不复刻（见 crate 文档）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use meow_providers::net::CancelToken;
use serde_json::{Map, Value};
use tokio::sync::{Mutex, oneshot};

use crate::errors::{
    ERROR_CODE_CONNECTION_CLOSED, ERROR_CODE_INVALID_REQUEST, ERROR_CODE_METHOD_NOT_FOUND,
    ERROR_CODE_REQUEST_TIMEOUT, LATEST_PROTOCOL_VERSION, McpFailure, SUPPORTED_PROTOCOL_VERSIONS,
};
use crate::js::is_valid_atob;
use crate::jsonrpc::{
    Incoming, cancelled_notification, classify, error_response, notification_message, numeric_id,
    request_message, result_response,
};

use super::transport::{EventSender, Transport, TransportEvent};

/// `DEFAULT_REQUEST_TIMEOUT_MSEC`
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 60_000;

/// 一次请求的选项（对应 SDK 的 `RequestOptions`）。
#[derive(Clone, Default)]
pub struct RequestOptions {
    pub timeout_ms: Option<u64>,
    pub cancel: Option<CancelToken>,
}

impl RequestOptions {
    pub fn with_timeout(timeout_ms: u64) -> Self {
        Self {
            timeout_ms: Some(timeout_ms),
            cancel: None,
        }
    }
}

/// `McpClientLike`：manager 只依赖这几个动作。
pub trait McpClient: Send + Sync {
    fn list_tools<'a>(
        &'a self,
        params: Option<Value>,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>>;

    fn call_tool<'a>(
        &'a self,
        params: Value,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>>;

    fn list_resources<'a>(
        &'a self,
        params: Option<Value>,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>>;

    fn read_resource<'a>(
        &'a self,
        params: Value,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>>;

    /// `getServerCapabilities()`
    fn server_capabilities(&self) -> Option<Value>;

    /// 方法是否存在（Node 侧靠 `client.listResources` 是不是 undefined）。
    fn has_list_resources(&self) -> bool {
        true
    }

    fn has_read_resource(&self) -> bool {
        true
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()>;

    /// `client.onclose = handler`（传 `None` 即 `= undefined`）。
    fn set_on_close(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>);
}

type Pending = oneshot::Sender<Result<Value, McpFailure>>;

/// JSON-RPC 客户端。
pub struct JsonRpcClient {
    transport: Arc<dyn Transport>,
    next_id: AtomicI64,
    pending: Mutex<HashMap<i64, Pending>>,
    capabilities: std::sync::Mutex<Option<Value>>,
    on_close: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    closed: AtomicBool,
    /// Node 的 `onerror` 收到的错误（诊断用）。
    errors: std::sync::Mutex<Vec<String>>,
    /// 上一次 `tools/list` 里声明了 `outputSchema` 的工具名。
    tools_with_output_schema: std::sync::Mutex<Vec<String>>,
}

impl JsonRpcClient {
    /// `new Client({ name, version })` + `client.connect(transport)`。
    ///
    /// 传输要在构造时拿到事件通道，所以这里收一个「给定通道造传输」的闭包。
    pub async fn connect<F>(
        make_transport: F,
        client_name: &str,
        client_version: &str,
    ) -> Result<Arc<Self>, McpFailure>
    where
        F: FnOnce(EventSender) -> Arc<dyn Transport>,
    {
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let transport = make_transport(events);
        let client = Arc::new(Self {
            transport: transport.clone(),
            next_id: AtomicI64::new(0),
            pending: Mutex::new(HashMap::new()),
            capabilities: std::sync::Mutex::new(None),
            on_close: std::sync::Mutex::new(None),
            closed: AtomicBool::new(false),
            errors: std::sync::Mutex::new(Vec::new()),
            tools_with_output_schema: std::sync::Mutex::new(Vec::new()),
        });
        client.spawn_dispatcher(receiver);

        if let Err(error) = client.handshake(client_name, client_version).await {
            // Node：初始化失败时 `void this.close()` 再抛
            client.close().await;
            return Err(error);
        }
        Ok(client)
    }

    async fn handshake(&self, client_name: &str, client_version: &str) -> Result<(), McpFailure> {
        self.transport.start().await?;
        let mut params = Map::new();
        params.insert(
            "protocolVersion".to_owned(),
            Value::String(LATEST_PROTOCOL_VERSION.to_owned()),
        );
        params.insert("capabilities".to_owned(), Value::Object(Map::new()));
        let mut client_info = Map::new();
        client_info.insert("name".to_owned(), Value::String(client_name.to_owned()));
        client_info.insert(
            "version".to_owned(),
            Value::String(client_version.to_owned()),
        );
        params.insert("clientInfo".to_owned(), Value::Object(client_info));

        let result = self
            .request(
                "initialize",
                Some(Value::Object(params)),
                RequestOptions::default(),
            )
            .await?;
        let protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| McpFailure::InvalidResult {
                message: "Server sent invalid initialize result: missing protocolVersion"
                    .to_owned(),
            })?;
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&protocol_version) {
            return Err(McpFailure::plain(format!(
                "Server's protocol version is not supported: {protocol_version}"
            )));
        }
        *self.capabilities.lock().expect("能力锁未被毒化") = result.get("capabilities").cloned();
        self.transport.set_protocol_version(protocol_version);
        self.transport
            .send(notification_message("notifications/initialized", None))
            .await?;
        Ok(())
    }

    fn spawn_dispatcher(
        self: &Arc<Self>,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<TransportEvent>,
    ) {
        let client = self.clone();
        tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                match event {
                    TransportEvent::Message(message) => client.handle_message(message).await,
                    TransportEvent::Error(failure) => {
                        client.record_error(failure.message());
                    }
                    TransportEvent::Close => {
                        client.handle_close().await;
                        break;
                    }
                }
            }
        });
    }

    fn record_error(&self, message: String) {
        let mut errors = self.errors.lock().expect("错误锁未被毒化");
        if errors.len() < 64 {
            errors.push(message);
        }
    }

    /// 诊断用：Node 的 `onerror` 收到的文案。
    pub fn errors(&self) -> Vec<String> {
        self.errors.lock().expect("错误锁未被毒化").clone()
    }

    async fn handle_message(&self, message: Value) {
        match classify(&message) {
            Incoming::Result { id, result } => {
                let Some(numeric) = numeric_id(&id) else {
                    self.record_error(format!(
                        "Received a response for an unknown message ID: {message}"
                    ));
                    return;
                };
                let sender = self.pending.lock().await.remove(&numeric);
                match sender {
                    Some(sender) => {
                        let _ = sender.send(Ok(result));
                    }
                    None => self.record_error(format!(
                        "Received a response for an unknown message ID: {message}"
                    )),
                }
            }
            Incoming::Error {
                id,
                code,
                message: text,
                data,
            } => {
                let numeric = id.as_ref().and_then(numeric_id);
                let failure = McpFailure::Rpc {
                    code,
                    message: text,
                    data,
                };
                match numeric {
                    Some(numeric) => {
                        if let Some(sender) = self.pending.lock().await.remove(&numeric) {
                            let _ = sender.send(Err(failure));
                        } else {
                            self.record_error(format!(
                                "Received a response for an unknown message ID: {message}"
                            ));
                        }
                    }
                    None => self.record_error(failure.message()),
                }
            }
            Incoming::Request { id, method, .. } => {
                // Node：`ping` 有默认 handler 回 `{}`，其余回 -32601
                let response = if method == "ping" {
                    result_response(&id, Value::Object(Map::new()))
                } else {
                    error_response(&id, ERROR_CODE_METHOD_NOT_FOUND, "Method not found")
                };
                let transport = self.transport.clone();
                tokio::spawn(async move {
                    let _ = transport.send(response).await;
                });
            }
            Incoming::Notification { .. } => {}
            Incoming::Unknown => {
                self.record_error(format!("Unknown message type: {message}"));
            }
        }
    }

    /// `_onclose`：先 `onclose?.()`，再把在途请求全部以 Connection closed 失败。
    async fn handle_close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let callback = self.on_close.lock().expect("onclose 锁未被毒化").clone();
        if let Some(callback) = callback {
            callback();
        }
        let pending: Vec<Pending> = {
            let mut guard = self.pending.lock().await;
            guard.drain().map(|(_, sender)| sender).collect()
        };
        for sender in pending {
            let _ = sender.send(Err(McpFailure::rpc(
                ERROR_CODE_CONNECTION_CLOSED,
                "Connection closed",
            )));
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        options: RequestOptions,
    ) -> Result<Value, McpFailure> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpFailure::plain("Not connected"));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);

        let message = request_message(method, params, id);
        if let Err(error) = self.transport.send(message).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }

        let timeout =
            Duration::from_millis(options.timeout_ms.unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS));
        let cancel = options.cancel.clone();
        tokio::select! {
            result = receiver => match result {
                Ok(value) => value,
                Err(_) => Err(McpFailure::rpc(ERROR_CODE_CONNECTION_CLOSED, "Connection closed")),
            },
            () = tokio::time::sleep(timeout) => {
                Err(self.cancel_request(id, format!(
                    "McpError: MCP error {ERROR_CODE_REQUEST_TIMEOUT}: Request timed out"
                ), McpFailure::rpc(ERROR_CODE_REQUEST_TIMEOUT, "Request timed out")).await)
            }
            () = wait_for_cancel(cancel) => {
                Err(self.cancel_request(id, "AbortError: This operation was aborted".to_owned(),
                    McpFailure::rpc(ERROR_CODE_REQUEST_TIMEOUT, "AbortError: This operation was aborted")).await)
            }
        }
    }

    /// SDK 的 `cancel(reason)`：摘掉处理器、发 `notifications/cancelled`、以 reason 失败。
    async fn cancel_request(&self, id: i64, reason: String, failure: McpFailure) -> McpFailure {
        self.pending.lock().await.remove(&id);
        let transport = self.transport.clone();
        let message = cancelled_notification(id, &reason);
        let handle = tokio::spawn(async move {
            let _ = transport.send(message).await;
        });
        // Node 不 await 这次发送，但 stdio 是同步写 stdin：给写出去的机会（最多 200ms，
        // 之后交给后台任务，避免 HTTP 的取消 POST 把调用方拖住）
        let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
        failure
    }
}

async fn wait_for_cancel(cancel: Option<CancelToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

impl McpClient for JsonRpcClient {
    fn list_tools<'a>(
        &'a self,
        params: Option<Value>,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async move {
            let result = self.request("tools/list", params, options).await?;
            validate_tools_list(&result)?;
            // 记下声明了 outputSchema 的工具：`callTool` 会据此要求 structuredContent
            let mut names = Vec::new();
            if let Some(tools) = result.get("tools").and_then(Value::as_array) {
                for tool in tools {
                    if tool.get("outputSchema").is_some() {
                        if let Some(name) = tool.get("name").and_then(Value::as_str) {
                            names.push(name.to_owned());
                        }
                    }
                }
            }
            *self
                .tools_with_output_schema
                .lock()
                .expect("outputSchema 缓存锁未被毒化") = names;
            Ok(result)
        })
    }

    fn call_tool<'a>(
        &'a self,
        params: Value,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async move {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let result = self.request("tools/call", Some(params), options).await?;
            validate_call_tool_result(&result)?;
            let has_output_schema = self
                .tools_with_output_schema
                .lock()
                .expect("outputSchema 缓存锁未被毒化")
                .contains(&name);
            if has_output_schema
                && result.get("structuredContent").is_none()
                && !matches!(result.get("isError"), Some(Value::Bool(true)))
            {
                return Err(McpFailure::rpc(
                    ERROR_CODE_INVALID_REQUEST,
                    format!(
                        "Tool {name} has an output schema but did not return structured content"
                    ),
                ));
            }
            Ok(result)
        })
    }

    fn list_resources<'a>(
        &'a self,
        params: Option<Value>,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async move {
            let result = self.request("resources/list", params, options).await?;
            validate_resources_list(&result)?;
            Ok(result)
        })
    }

    fn read_resource<'a>(
        &'a self,
        params: Value,
        options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async move {
            let result = self
                .request("resources/read", Some(params), options)
                .await?;
            validate_read_resource(&result)?;
            Ok(result)
        })
    }

    fn server_capabilities(&self) -> Option<Value> {
        self.capabilities.lock().expect("能力锁未被毒化").clone()
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // Node：`await this._transport?.close()`；断开后 `_transport` 已被清空
            if !self.closed.load(Ordering::SeqCst) {
                self.transport.close().await;
            }
        })
    }

    fn set_on_close(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.on_close.lock().expect("onclose 锁未被毒化") = callback;
    }
}

/// `ListToolsResultSchema` 的结构性要求。
fn validate_tools_list(result: &Value) -> Result<(), McpFailure> {
    let Some(tools) = result.get("tools").and_then(Value::as_array) else {
        return Err(invalid_result("tools/list result is missing a tools array"));
    };
    for tool in tools {
        let Some(object) = tool.as_object() else {
            return Err(invalid_result("tools/list entry is not an object"));
        };
        if !object.get("name").is_some_and(Value::is_string) {
            return Err(invalid_result("tools/list entry is missing name"));
        }
        if let Some(description) = object.get("description") {
            if !description.is_string() {
                return Err(invalid_result(
                    "tools/list entry has a non-string description",
                ));
            }
        }
        let Some(input_schema) = object.get("inputSchema").and_then(Value::as_object) else {
            return Err(invalid_result("tools/list entry is missing inputSchema"));
        };
        if input_schema.get("type").and_then(Value::as_str) != Some("object") {
            return Err(invalid_result("inputSchema.type must be \"object\""));
        }
        if let Some(properties) = input_schema.get("properties") {
            let Some(map) = properties.as_object() else {
                return Err(invalid_result("inputSchema.properties must be an object"));
            };
            for value in map.values() {
                // `AssertObjectSchema`：非 null 的对象（数组也算 typeof "object"）
                if !(value.is_object() || value.is_array()) {
                    return Err(invalid_result(
                        "inputSchema.properties values must be objects",
                    ));
                }
            }
        }
        if let Some(required) = input_schema.get("required") {
            let Some(items) = required.as_array() else {
                return Err(invalid_result("inputSchema.required must be an array"));
            };
            if !items.iter().all(Value::is_string) {
                return Err(invalid_result("inputSchema.required must hold strings"));
            }
        }
    }
    Ok(())
}

/// `CallToolResultSchema` 的结构性要求（`content` 缺省是 `[]`）。
fn validate_call_tool_result(result: &Value) -> Result<(), McpFailure> {
    if let Some(content) = result.get("content") {
        let Some(blocks) = content.as_array() else {
            return Err(invalid_result("tools/call content must be an array"));
        };
        for block in blocks {
            if !is_valid_content_block(block) {
                return Err(invalid_result(
                    "tools/call content block is not a valid MCP block",
                ));
            }
        }
    }
    if let Some(is_error) = result.get("isError") {
        if !is_error.is_boolean() {
            return Err(invalid_result("tools/call isError must be a boolean"));
        }
    }
    if let Some(structured) = result.get("structuredContent") {
        if !structured.is_object() {
            return Err(invalid_result(
                "tools/call structuredContent must be an object",
            ));
        }
    }
    Ok(())
}

/// `ContentBlockSchema`（text / image / audio / resource / resource_link 的并集）。
fn is_valid_content_block(block: &Value) -> bool {
    let Some(object) = block.as_object() else {
        return false;
    };
    match object.get("type").and_then(Value::as_str) {
        Some("text") => object.get("text").is_some_and(Value::is_string),
        Some("image" | "audio") => {
            object
                .get("data")
                .and_then(Value::as_str)
                .is_some_and(is_valid_atob)
                && object.get("mimeType").is_some_and(Value::is_string)
        }
        Some("resource") => object
            .get("resource")
            .is_some_and(is_valid_resource_contents),
        // `ResourceLinkSchema = ResourceSchema.extend(...)`：`name` 是必填
        Some("resource_link") => {
            object.get("uri").is_some_and(Value::is_string)
                && object.get("name").is_some_and(Value::is_string)
        }
        _ => false,
    }
}

/// `TextResourceContents | BlobResourceContents`。
fn is_valid_resource_contents(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if !object.get("uri").is_some_and(Value::is_string) {
        return false;
    }
    if let Some(mime) = object.get("mimeType") {
        if !mime.is_string() {
            return false;
        }
    }
    let has_text = object.get("text").is_some_and(Value::is_string);
    let has_blob = object
        .get("blob")
        .and_then(Value::as_str)
        .is_some_and(is_valid_atob);
    has_text || has_blob
}

fn validate_resources_list(result: &Value) -> Result<(), McpFailure> {
    let Some(resources) = result.get("resources").and_then(Value::as_array) else {
        return Err(invalid_result(
            "resources/list result is missing a resources array",
        ));
    };
    for resource in resources {
        let Some(object) = resource.as_object() else {
            return Err(invalid_result("resources/list entry is not an object"));
        };
        if !object.get("uri").is_some_and(Value::is_string) {
            return Err(invalid_result("resources/list entry is missing uri"));
        }
        if let Some(name) = object.get("name") {
            if !name.is_string() {
                return Err(invalid_result("resources/list entry has a non-string name"));
            }
        }
        if let Some(size) = object.get("size") {
            if !size.is_number() {
                return Err(invalid_result("resources/list entry has a non-number size"));
            }
        }
    }
    Ok(())
}

fn validate_read_resource(result: &Value) -> Result<(), McpFailure> {
    let Some(contents) = result.get("contents").and_then(Value::as_array) else {
        return Err(invalid_result(
            "resources/read result is missing a contents array",
        ));
    };
    for content in contents {
        if !is_valid_resource_contents(content) {
            return Err(invalid_result(
                "resources/read contents entry is not a valid resource content",
            ));
        }
    }
    Ok(())
}

fn invalid_result(message: &str) -> McpFailure {
    McpFailure::InvalidResult {
        message: message.to_owned(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tools_list_validation_matches_the_schema_requirements() {
        assert!(validate_tools_list(&json!({ "tools": [] })).is_ok());
        assert!(validate_tools_list(&json!({})).is_err());
        assert!(
            validate_tools_list(&json!({
                "tools": [{ "name": "a", "inputSchema": { "type": "object" } }]
            }))
            .is_ok()
        );
        // inputSchema.type 必须是字面量 object
        assert!(
            validate_tools_list(&json!({
                "tools": [{ "name": "a", "inputSchema": { "type": "string" } }]
            }))
            .is_err()
        );
        // properties 的值必须是非 null 对象
        assert!(
            validate_tools_list(&json!({
                "tools": [{ "name": "a", "inputSchema": { "type": "object", "properties": { "x": "s" } } }]
            }))
            .is_err()
        );
        // required 必须是字符串数组
        assert!(
            validate_tools_list(&json!({
                "tools": [{ "name": "a", "inputSchema": { "type": "object", "required": [1] } }]
            }))
            .is_err()
        );
    }

    #[test]
    fn content_blocks_follow_the_union() {
        assert!(is_valid_content_block(
            &json!({ "type": "text", "text": "x" })
        ));
        assert!(!is_valid_content_block(&json!({ "type": "text" })));
        assert!(is_valid_content_block(
            &json!({ "type": "image", "data": "aGk=", "mimeType": "image/png" })
        ));
        // image 必须有 mimeType（SDK 的 schema 里是必填）
        assert!(!is_valid_content_block(
            &json!({ "type": "image", "data": "aGk=" })
        ));
        assert!(is_valid_content_block(
            &json!({ "type": "resource", "resource": { "uri": "u", "text": "t" } })
        ));
        assert!(!is_valid_content_block(
            &json!({ "type": "resource", "resource": { "uri": "u" } })
        ));
        assert!(is_valid_content_block(
            &json!({ "type": "resource_link", "uri": "u", "name": "n" })
        ));
        assert!(!is_valid_content_block(
            &json!({ "type": "resource_link", "uri": "u" })
        ));
        assert!(!is_valid_content_block(&json!({ "type": "mystery" })));
    }

    #[test]
    fn call_tool_result_defaults_content_to_empty() {
        assert!(validate_call_tool_result(&json!({})).is_ok());
        assert!(validate_call_tool_result(&json!({ "content": [] })).is_ok());
        assert!(validate_call_tool_result(&json!({ "content": {} })).is_err());
        assert!(validate_call_tool_result(&json!({ "isError": "yes" })).is_err());
    }
}
