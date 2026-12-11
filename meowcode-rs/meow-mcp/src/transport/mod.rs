//! 三种传输：stdio（子进程）、Streamable HTTP、SSE（旧版 HTTP+SSE）。
//!
//! 每个传输只负责「把一条 JSON-RPC 消息送出去」与「把收到的消息 / 错误 / 断开事件推给客户端」。
//! 客户端（[`crate::client`]）负责请求 id、超时、取消与握手。
//!
//! 刻意没有引 MCP 的 Rust SDK：Node 侧的可观测行为（握手参数、请求 id 从 0 自增、
//! `notifications/cancelled` 的形状、超时与断连的报错文案）都要逐条对齐，
//! 换成另一套 SDK 的默认行为只会更远。

pub mod http;
pub mod sse;
pub mod stdio;

use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::errors::McpFailure;
use meow_providers::net::LineSplitter;

/// 传输推给客户端的事件。
#[derive(Debug, Clone, PartialEq)]
pub enum TransportEvent {
    /// 一条**已通过严格分类**的 JSON-RPC 消息。
    Message(Value),
    /// 传输层错误（Node 的 `transport.onerror`）。
    Error(McpFailure),
    /// 连接断开（Node 的 `transport.onclose`）。
    Close,
}

/// 事件通道：传输只管发，客户端起一个任务收。
pub type EventSender = tokio::sync::mpsc::UnboundedSender<TransportEvent>;

/// 一帧 SSE 事件（`eventsource-parser` 的产物）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

/// 增量 SSE 分帧。
///
/// 只在**空行**处派发（WHATWG 规范），流尾没有空行收尾的残帧不派发——和
/// `eventsource-parser/stream` 一致。`data` 多行用 `\n` 连接；`:` 开头的是注释。
#[derive(Debug, Default)]
pub struct SseParser {
    splitter: LineSplitter,
    event: String,
    data: Vec<String>,
    id: Option<String>,
    retry: Option<u64>,
    has_field: bool,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut events = Vec::new();
        for line in self.splitter.push(chunk) {
            if line.is_empty() {
                if let Some(event) = self.dispatch() {
                    events.push(event);
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, rest)) => (field, rest.strip_prefix(' ').unwrap_or(rest)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => {
                    self.event = value.to_owned();
                    self.has_field = true;
                }
                "data" => {
                    self.data.push(value.to_owned());
                    self.has_field = true;
                }
                "id" => {
                    if !value.contains('\0') {
                        self.id = Some(value.to_owned());
                        self.has_field = true;
                    }
                }
                "retry" if !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()) => {
                    self.retry = value.parse().ok();
                    self.has_field = true;
                }
                _ => {}
            }
        }
        events
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        if !self.has_field {
            return None;
        }
        let event = SseEvent {
            event: std::mem::take(&mut self.event),
            data: self.data.join("\n"),
            id: self.id.take(),
            retry: self.retry.take(),
        };
        self.data.clear();
        self.has_field = false;
        Some(event)
    }
}

/// 传输抽象。
pub trait Transport: Send + Sync {
    /// `transport.start()`。
    fn start<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>>;
    /// `transport.send(message)`。
    fn send<'a>(&'a self, message: Value) -> BoxFuture<'a, Result<(), McpFailure>>;
    /// `transport.close()`。
    fn close<'a>(&'a self) -> BoxFuture<'a, ()>;
    /// `transport.setProtocolVersion(version)`（HTTP 系传输才用）。
    fn set_protocol_version(&self, _version: &str) {}
    /// `transport.sessionId`。
    fn session_id(&self) -> Option<String> {
        None
    }
}
