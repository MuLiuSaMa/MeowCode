//! Streamable HTTP 传输：POST 发消息，响应可能是 `application/json` 或 `text/event-stream`。
//!
//! 对齐 SDK 的 `StreamableHTTPClientTransport`（`mcp.ts` 只用这一种 HTTP 传输）：
//!
//! - `start()` 不发任何请求（Node 只建 AbortController）；
//! - 每次 POST 的头：`mcp-session-id`（收到过才带）+ `mcp-protocol-version`（握手后才有），
//!   再让配置里的 headers 覆盖同名项，最后**强制** `content-type: application/json` 与
//!   `accept: application/json, text/event-stream`；
//! - 响应头里的 `mcp-session-id` 会被记住；
//! - 非 2xx → `StreamableHTTPError(status, "Error POSTing to endpoint: <body>")`；
//! - 202 → 无响应体；若是 `notifications/initialized` 就顺手开一条 GET SSE 流（服务器不支持
//!   GET 时回 405，视为正常）；
//! - 带 id 的请求：响应必须是 SSE 或 JSON，否则 `StreamableHTTPError(-1, "Unexpected content type: …")`；
//!   JSON 响应里的**任何一条**消息不合法就整体失败（Node 的 `map(parse)` 语义）；
//! - SSE 流结束且没收到响应时，按 `1000ms × 1.5^n`（上限 30s，最多 2 次）重连。
//!
//! HTTP 走 `meow_providers::net::Transport`，不引第二套 reqwest。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use meow_providers::net::{
    ByteStream, Headers, HttpRequest, Transport as HttpSender, TransportError, header_value,
};
use serde_json::Value;

use crate::errors::McpFailure;
use crate::jsonrpc::{Incoming, classify};

use super::{EventSender, SseParser, Transport, TransportEvent};

/// `DEFAULT_STREAMABLE_HTTP_RECONNECTION_OPTIONS`
const RECONNECT_INITIAL_DELAY_MS: f64 = 1000.0;
const RECONNECT_GROW_FACTOR: f64 = 1.5;
const RECONNECT_MAX_DELAY_MS: f64 = 30_000.0;
const RECONNECT_MAX_RETRIES: u32 = 2;

#[derive(Default, Clone)]
struct HttpState {
    session_id: Option<String>,
    protocol_version: Option<String>,
}

/// 任务之间共享的上下文（读流 / 重连都要用）。
struct StreamContext {
    url: String,
    config_headers: Headers,
    sender: Arc<dyn HttpSender>,
    events: EventSender,
    closed: Arc<AtomicBool>,
}

impl StreamContext {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// `_handleSseStream`：读一条 SSE 流，把 `message` 事件交给客户端。
    fn spawn_reader(
        self: &Arc<Self>,
        body: ByteStream,
        reconnectable: bool,
        replay_id: Option<i64>,
        state: HttpState,
    ) {
        let context = self.clone();
        tokio::spawn(async move {
            let mut body = body;
            let mut parser = SseParser::default();
            let mut last_event_id: Option<String> = None;
            let mut has_priming_event = false;
            let mut received_response = false;

            while let Some(item) = body.next().await {
                if context.is_closed() {
                    return;
                }
                let chunk =
                    match item {
                        Ok(chunk) => chunk,
                        Err(TransportError::Body(message))
                        | Err(TransportError::Connect(message)) => {
                            let _ = context.events.send(TransportEvent::Error(McpFailure::plain(
                                format!("SSE stream disconnected: {message}"),
                            )));
                            break;
                        }
                    };
                for event in parser.push(&chunk) {
                    if let Some(id) = event.id.clone() {
                        last_event_id = Some(id);
                        has_priming_event = true;
                    }
                    if event.data.is_empty() {
                        continue;
                    }
                    if !event.event.is_empty() && event.event != "message" {
                        continue;
                    }
                    match serde_json::from_str::<Value>(&event.data) {
                        Ok(mut value) if !matches!(classify(&value), Incoming::Unknown) => {
                            if matches!(classify(&value), Incoming::Result { .. }) {
                                received_response = true;
                                if let (Some(replay), Some(object)) =
                                    (replay_id, value.as_object_mut())
                                {
                                    object.insert("id".to_owned(), Value::from(replay));
                                }
                            }
                            let _ = context.events.send(TransportEvent::Message(value));
                        }
                        Ok(other) => {
                            let _ = context.events.send(TransportEvent::Error(McpFailure::plain(
                                format!("Unknown message type: {other}"),
                            )));
                        }
                        Err(error) => {
                            let _ = context
                                .events
                                .send(TransportEvent::Error(McpFailure::plain(error.to_string())));
                        }
                    }
                }
            }

            // 流结束：没收到响应就按退避重连（`_scheduleReconnection`）
            let can_resume = reconnectable || has_priming_event;
            if can_resume && !received_response && !context.is_closed() {
                context.schedule_reconnection(state, last_event_id, 0);
            }
        });
    }

    /// `_scheduleReconnection`：最多 2 次，间隔 `1000 × 1.5^n`（上限 30s）。
    fn schedule_reconnection(
        self: &Arc<Self>,
        state: HttpState,
        resumption_token: Option<String>,
        attempt: u32,
    ) {
        if attempt >= RECONNECT_MAX_RETRIES {
            let _ = self
                .events
                .send(TransportEvent::Error(McpFailure::plain(format!(
                    "Maximum reconnection attempts ({RECONNECT_MAX_RETRIES}) exceeded."
                ))));
            return;
        }
        let delay = (RECONNECT_INITIAL_DELAY_MS * RECONNECT_GROW_FACTOR.powi(attempt as i32))
            .min(RECONNECT_MAX_DELAY_MS);
        let context = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay as u64)).await;
            if context.is_closed() {
                return;
            }
            match context
                .open_sse_stream(state.clone(), resumption_token.clone())
                .await
            {
                Ok(()) => {}
                Err(error) => {
                    let _ = context
                        .events
                        .send(TransportEvent::Error(McpFailure::plain(format!(
                            "Failed to reconnect SSE stream: {}",
                            error.message()
                        ))));
                    context.schedule_reconnection(state, resumption_token, attempt + 1);
                }
            }
        });
    }

    /// `_startOrAuthSse`：开一条 GET SSE 流；405 视为「服务器不提供」，正常返回。
    async fn open_sse_stream(
        self: &Arc<Self>,
        state: HttpState,
        resumption_token: Option<String>,
    ) -> Result<(), McpFailure> {
        let mut headers = base_headers(&state, &self.config_headers);
        set_header(&mut headers, "accept", "text/event-stream");
        if let Some(token) = &resumption_token {
            set_header(&mut headers, "last-event-id", token);
        }
        let response = self
            .sender
            .send(HttpRequest {
                method: "GET".to_owned(),
                url: self.url.clone(),
                headers,
                body: Vec::new(),
            })
            .await
            .map_err(|error| McpFailure::plain(error.to_string()))?;
        if !(200..300).contains(&response.status) {
            if response.status == 405 {
                return Ok(());
            }
            return Err(McpFailure::Http {
                code: i64::from(response.status),
                message: format!(
                    "Failed to open SSE stream: {}",
                    status_text(response.status)
                ),
            });
        }
        self.spawn_reader(response.body, true, None, state);
        Ok(())
    }
}

/// `_commonHeaders()`：`mcp-session-id` + `mcp-protocol-version`，配置头覆盖同名项。
fn base_headers(state: &HttpState, config_headers: &Headers) -> Headers {
    let mut out: Headers = Vec::new();
    if let Some(session) = &state.session_id {
        out.push(("mcp-session-id".to_owned(), session.clone()));
    }
    if let Some(version) = &state.protocol_version {
        out.push(("mcp-protocol-version".to_owned(), version.clone()));
    }
    for (key, value) in config_headers {
        set_header(&mut out, key, value);
    }
    out
}

/// 大小写不敏感地覆盖 / 追加一个头（`new Headers({...})` 的语义）。
fn set_header(headers: &mut Headers, name: &str, value: &str) {
    match headers
        .iter_mut()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        Some(slot) => slot.1 = value.to_owned(),
        None => headers.push((name.to_lowercase(), value.to_owned())),
    }
}

/// `mediaTypeEssence`：取 `type/subtype`，参数段忽略，大小写不敏感。
pub fn media_type_essence(header: Option<&str>) -> Option<String> {
    let header = header?;
    if header.is_empty() {
        return None;
    }
    let (essence, tail) = match header.split_once(';') {
        Some((essence, tail)) => (essence.trim(), tail),
        None => (header.trim(), ""),
    };
    let lower = essence.to_lowercase();
    if !looks_like_media_type(&lower) && (lower.is_empty() || tail.contains(',')) {
        // 参数段畸形时 Node 仍取 `;` 前的部分；带逗号（重复头）则整体无 essence
        return None;
    }
    if lower.is_empty() { None } else { Some(lower) }
}

fn looks_like_media_type(value: &str) -> bool {
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    let token = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(ch))
    };
    token(kind) && token(subtype)
}

/// 常见状态码的 `statusText`（`meow_providers::net::HttpResponse` 不带原因短语）。
fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// `await response.text()`；读失败时 Node 拿到 `null`。
async fn collect_body(mut body: ByteStream) -> Option<String> {
    let mut bytes = Vec::new();
    while let Some(item) = body.next().await {
        match item {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(_) => return None,
        }
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Streamable HTTP 传输。
pub struct StreamableHttpTransport {
    context: Arc<StreamContext>,
    state: std::sync::Mutex<HttpState>,
}

impl StreamableHttpTransport {
    pub fn new(
        url: impl Into<String>,
        config_headers: Headers,
        sender: Arc<dyn HttpSender>,
        events: EventSender,
    ) -> Self {
        Self {
            context: Arc::new(StreamContext {
                url: url.into(),
                config_headers,
                sender,
                events,
                closed: Arc::new(AtomicBool::new(false)),
            }),
            state: std::sync::Mutex::new(HttpState::default()),
        }
    }

    fn snapshot(&self) -> HttpState {
        self.state.lock().expect("HTTP 状态未被毒化").clone()
    }

    fn remember_session(&self, headers: &Headers) {
        if let Some(session) = header_value(headers, "mcp-session-id") {
            let mut state = self.state.lock().expect("HTTP 状态未被毒化");
            state.session_id = Some(session.to_owned());
        }
    }
}

impl Transport for StreamableHttpTransport {
    fn start<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>> {
        // Node 的 `start()` 只建 AbortController，不发请求
        Box::pin(async move { Ok(()) })
    }

    fn send<'a>(&'a self, message: Value) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            if self.context.is_closed() {
                return Err(McpFailure::plain("Not connected"));
            }
            let state = self.snapshot();
            let mut headers = base_headers(&state, &self.context.config_headers);
            set_header(&mut headers, "content-type", "application/json");
            set_header(
                &mut headers,
                "accept",
                "application/json, text/event-stream",
            );
            let body = serde_json::to_vec(&message).map_err(|error| {
                McpFailure::plain(format!("failed to serialize message: {error}"))
            })?;

            let response = self
                .context
                .sender
                .send(HttpRequest {
                    method: "POST".to_owned(),
                    url: self.context.url.clone(),
                    headers,
                    body,
                })
                .await
                .map_err(|error| McpFailure::plain(error.to_string()))?;
            self.remember_session(&response.headers);

            if !(200..300).contains(&response.status) {
                let text = collect_body(response.body).await;
                return Err(McpFailure::Http {
                    code: i64::from(response.status),
                    message: format!(
                        "Error POSTing to endpoint: {}",
                        text.as_deref().unwrap_or("null")
                    ),
                });
            }

            if response.status == 202 {
                drop(response.body);
                // 初始化完成通知：顺手开一条 GET SSE 流（不支持就 405，忽略）
                if message.get("method").and_then(Value::as_str)
                    == Some("notifications/initialized")
                {
                    let context = self.context.clone();
                    let state = self.snapshot();
                    tokio::spawn(async move {
                        if let Err(error) = context.open_sse_stream(state, None).await {
                            let _ = context.events.send(TransportEvent::Error(error));
                        }
                    });
                }
                return Ok(());
            }

            let has_request = message.get("method").is_some()
                && message.get("id").is_some_and(|id| !id.is_null());
            if !has_request {
                drop(response.body);
                return Ok(());
            }

            let content_type = header_value(&response.headers, "content-type").map(str::to_owned);
            match media_type_essence(content_type.as_deref()).as_deref() {
                Some("text/event-stream") => {
                    self.context
                        .spawn_reader(response.body, false, None, self.snapshot());
                    Ok(())
                }
                Some("application/json") => {
                    let Some(text) = collect_body(response.body).await else {
                        return Err(McpFailure::plain("failed to read response body"));
                    };
                    let parsed: Value = serde_json::from_str(&text)
                        .map_err(|error| McpFailure::plain(error.to_string()))?;
                    let items: Vec<Value> = match parsed {
                        Value::Array(items) => items,
                        other => vec![other],
                    };
                    // Node 的 `data.map(msg => JSONRPCMessageSchema.parse(msg))`：任何一条不合法
                    // 就整体抛错，且**一条都不投递**
                    for item in &items {
                        if matches!(classify(item), Incoming::Unknown) {
                            return Err(McpFailure::plain(format!("Unknown message type: {item}")));
                        }
                    }
                    for item in items {
                        let _ = self.context.events.send(TransportEvent::Message(item));
                    }
                    Ok(())
                }
                _ => Err(McpFailure::Http {
                    code: -1,
                    message: format!(
                        "Unexpected content type: {}",
                        content_type.as_deref().unwrap_or("null")
                    ),
                }),
            }
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // Node：清重连计时器 + abort + `onclose?.()`
            if !self.context.closed.swap(true, Ordering::SeqCst) {
                let _ = self.context.events.send(TransportEvent::Close);
            }
        })
    }

    fn set_protocol_version(&self, version: &str) {
        let mut state = self.state.lock().expect("HTTP 状态未被毒化");
        state.protocol_version = Some(version.to_owned());
    }

    fn session_id(&self) -> Option<String> {
        let state = self.state.lock().expect("HTTP 状态未被毒化");
        state.session_id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_type_essence_ignores_parameters_and_case() {
        assert_eq!(
            media_type_essence(Some("Application/JSON; charset=utf-8")).as_deref(),
            Some("application/json")
        );
        assert_eq!(
            media_type_essence(Some("text/event-stream")).as_deref(),
            Some("text/event-stream")
        );
        assert_eq!(media_type_essence(None), None);
        assert_eq!(media_type_essence(Some("")), None);
        // `text/plain; a=application/json` 的 essence 是 text/plain，不能按子串找
        assert_eq!(
            media_type_essence(Some("text/plain; a=application/json")).as_deref(),
            Some("text/plain")
        );
    }

    #[test]
    fn headers_are_overridden_case_insensitively() {
        let mut headers: Headers = vec![("mcp-session-id".to_owned(), "s".to_owned())];
        set_header(&mut headers, "MCP-Session-Id", "override");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].1, "override");
        set_header(&mut headers, "accept", "x");
        assert_eq!(headers.len(), 2);
    }

    #[test]
    fn base_headers_put_config_after_session_and_protocol() {
        let state = HttpState {
            session_id: Some("sid".to_owned()),
            protocol_version: Some("2025-06-18".to_owned()),
        };
        let config: Headers = vec![
            ("MCP-Protocol-Version".to_owned(), "override".to_owned()),
            ("authorization".to_owned(), "Bearer t".to_owned()),
        ];
        let headers = base_headers(&state, &config);
        assert_eq!(
            headers,
            vec![
                ("mcp-session-id".to_owned(), "sid".to_owned()),
                ("mcp-protocol-version".to_owned(), "override".to_owned()),
                ("authorization".to_owned(), "Bearer t".to_owned()),
            ]
        );
    }
}
