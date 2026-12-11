//! 旧版 HTTP+SSE 传输（GET 收消息、POST 发消息）。
//!
//! **Node 的 `createStdioOrHttpClient` 从不选它**（`src/plugins/mcp.ts` 只有 stdio 与
//! Streamable HTTP 两条分支），所以这一条没有 Node 侧的对照物：按 MCP 规范的
//! HTTP+SSE 传输与 SDK `SSEClientTransport` 的可观测形状实现，契约测试只验证
//! 「Rust 自己连假服务器能跑通」，不与 Node 录制逐字节比。
//!
//! 形状：
//! - `start()`：GET `<url>`（`Accept: text/event-stream`），等到 `event: endpoint` 才 resolve；
//!   endpoint 必须是同源，否则报 `Endpoint origin does not match connection origin: …`；
//! - `send()`：POST 到 endpoint（`content-type: application/json`），非 2xx 报
//!   `Error POSTing to endpoint (HTTP <status>): <body>`；
//! - `close()`：断开并推 `Close`。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use meow_providers::net::{
    ByteStream, Headers, HttpRequest, Transport as HttpSender, TransportError, header_value,
};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::errors::McpFailure;
use crate::jsonrpc::{Incoming, classify};
use crate::url::{ParsedUrl, parse_url};

use super::{EventSender, SseParser, Transport, TransportEvent};

/// `SseError`：Node 的文案是 `SSE error: <message>`。
fn sse_error(code: i64, message: &str) -> McpFailure {
    McpFailure::Plain {
        name: "SseError".to_owned(),
        message: format!("SSE error: {message} (code {code})"),
    }
}

fn set_header(headers: &mut Headers, name: &str, value: &str) {
    match headers
        .iter_mut()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        Some(slot) => slot.1 = value.to_owned(),
        None => headers.push((name.to_lowercase(), value.to_owned())),
    }
}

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

/// 旧版 SSE 传输。
pub struct SseTransport {
    url: ParsedUrl,
    config_headers: Headers,
    sender: Arc<dyn HttpSender>,
    events: EventSender,
    protocol_version: std::sync::Mutex<Option<String>>,
    endpoint: Mutex<Option<String>>,
    closed: Arc<AtomicBool>,
    started: AtomicBool,
}

impl SseTransport {
    pub fn new(
        url: ParsedUrl,
        config_headers: Headers,
        sender: Arc<dyn HttpSender>,
        events: EventSender,
    ) -> Self {
        Self {
            url,
            config_headers,
            sender,
            events,
            protocol_version: std::sync::Mutex::new(None),
            endpoint: Mutex::new(None),
            closed: Arc::new(AtomicBool::new(false)),
            started: AtomicBool::new(false),
        }
    }

    fn common_headers(&self) -> Headers {
        let mut out: Headers = Vec::new();
        if let Some(version) = self
            .protocol_version
            .lock()
            .expect("协议版本锁未被毒化")
            .as_ref()
        {
            out.push(("mcp-protocol-version".to_owned(), version.clone()));
        }
        for (key, value) in &self.config_headers {
            set_header(&mut out, key, value);
        }
        out
    }
}

impl Transport for SseTransport {
    fn start<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            if self.started.swap(true, Ordering::SeqCst) {
                return Err(McpFailure::plain(
                    "SSEClientTransport already started! If using Client class, note that connect() calls start() automatically.",
                ));
            }
            let mut headers = self.common_headers();
            set_header(&mut headers, "accept", "text/event-stream");
            let response = self
                .sender
                .send(HttpRequest {
                    method: "GET".to_owned(),
                    url: self.url.href(),
                    headers,
                    body: Vec::new(),
                })
                .await
                .map_err(|error| McpFailure::plain(error.to_string()))?;
            if !(200..300).contains(&response.status) {
                let text = collect_body(response.body).await.unwrap_or_default();
                return Err(sse_error(
                    i64::from(response.status),
                    &format!("Failed to open SSE stream: {text}"),
                ));
            }

            let (endpoint_tx, endpoint_rx) =
                tokio::sync::oneshot::channel::<Result<String, McpFailure>>();
            let endpoint_tx = Arc::new(Mutex::new(Some(endpoint_tx)));
            let events = self.events.clone();
            let closed = self.closed.clone();
            let base = self.url.clone();
            tokio::spawn(async move {
                let mut body = response.body;
                let mut parser = SseParser::default();
                while let Some(item) = body.next().await {
                    if closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let chunk = match item {
                        Ok(chunk) => chunk,
                        Err(TransportError::Body(message))
                        | Err(TransportError::Connect(message)) => {
                            let _ = events.send(TransportEvent::Error(McpFailure::plain(format!(
                                "SSE stream disconnected: {message}"
                            ))));
                            break;
                        }
                    };
                    for event in parser.push(&chunk) {
                        if event.event == "endpoint" {
                            let resolved = base.join(&event.data);
                            let outcome = match resolved {
                                Some(url) if url.origin() == base.origin() => Ok(url.href()),
                                Some(url) => Err(McpFailure::plain(format!(
                                    "Endpoint origin does not match connection origin: {}",
                                    url.origin()
                                ))),
                                None => Err(McpFailure::plain("Invalid endpoint URL")),
                            };
                            if let Some(sender) = endpoint_tx.lock().await.take() {
                                let _ = sender.send(outcome);
                            }
                            continue;
                        }
                        if event.data.is_empty() {
                            continue;
                        }
                        if !event.event.is_empty() && event.event != "message" {
                            continue;
                        }
                        match serde_json::from_str::<Value>(&event.data) {
                            Ok(value) if !matches!(classify(&value), Incoming::Unknown) => {
                                let _ = events.send(TransportEvent::Message(value));
                            }
                            Ok(other) => {
                                let _ = events.send(TransportEvent::Error(McpFailure::plain(
                                    format!("Unknown message type: {other}"),
                                )));
                            }
                            Err(error) => {
                                let _ = events.send(TransportEvent::Error(McpFailure::plain(
                                    error.to_string(),
                                )));
                            }
                        }
                    }
                }
                // 流结束：还没拿到 endpoint 就让 start() 失败
                if let Some(sender) = endpoint_tx.lock().await.take() {
                    let _ = sender.send(Err(McpFailure::plain(
                        "SSE stream closed before the endpoint event",
                    )));
                }
            });

            match endpoint_rx.await {
                Ok(Ok(endpoint)) => {
                    *self.endpoint.lock().await = Some(endpoint);
                    Ok(())
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err(McpFailure::plain(
                    "SSE stream closed before the endpoint event",
                )),
            }
        })
    }

    fn send<'a>(&'a self, message: Value) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            let endpoint = self
                .endpoint
                .lock()
                .await
                .clone()
                .ok_or_else(|| McpFailure::plain("Not connected"))?;
            let mut headers = self.common_headers();
            set_header(&mut headers, "content-type", "application/json");
            let body = serde_json::to_vec(&message).map_err(|error| {
                McpFailure::plain(format!("failed to serialize message: {error}"))
            })?;
            let response = self
                .sender
                .send(HttpRequest {
                    method: "POST".to_owned(),
                    url: endpoint,
                    headers,
                    body,
                })
                .await
                .map_err(|error| McpFailure::plain(error.to_string()))?;
            if !(200..300).contains(&response.status) {
                let text = collect_body(response.body).await;
                return Err(McpFailure::plain(format!(
                    "Error POSTing to endpoint (HTTP {}): {}",
                    response.status,
                    text.as_deref().unwrap_or("null")
                )));
            }
            drop(response.body);
            Ok(())
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if !self.closed.swap(true, Ordering::SeqCst) {
                let _ = self.events.send(TransportEvent::Close);
            }
        })
    }

    fn set_protocol_version(&self, version: &str) {
        let mut guard = self.protocol_version.lock().expect("协议版本锁未被毒化");
        *guard = Some(version.to_owned());
    }
}

/// 便捷构造：URL 解析失败时返回 `Invalid URL`（Node 的 `new URL` 会抛 `TypeError: Invalid URL`）。
pub fn new_sse_transport(
    url: &str,
    config_headers: Headers,
    sender: Arc<dyn HttpSender>,
    events: EventSender,
) -> Result<SseTransport, McpFailure> {
    let parsed = parse_url(url).ok_or_else(|| McpFailure::plain("Invalid URL"))?;
    let _ = header_value(&config_headers, "accept");
    Ok(SseTransport::new(parsed, config_headers, sender, events))
}
