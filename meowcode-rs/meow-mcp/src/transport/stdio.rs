//! stdio 传输：spawn 子进程，stdin 写 `JSON.stringify(message) + "\n"`，stdout 按行读。
//!
//! 对齐 SDK 的 `StdioClientTransport`：
//!
//! - 子进程环境 = 父进程全部环境变量 + 配置里的 `env`（`mcp.ts` 传的是完整 `process.env`
//!   再叠配置，所以 SDK 自己的 `getDefaultEnvironment()` 白名单被整体覆盖）；
//! - `stdio: ['pipe', 'pipe', 'inherit']`——stderr 直接继承（Node 的默认值）；
//! - Windows 上 `windowsHide: true`；
//! - 读缓冲上限 10MB，超限就报错并断开；
//! - `close()`：先关 stdin，最多等 2s；还没退就 kill，再等 2s；仍不退出再 kill 一次。

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify};

use crate::errors::McpFailure;
use crate::jsonrpc::{Incoming, classify};

use super::{EventSender, Transport, TransportEvent};

/// `STDIO_DEFAULT_MAX_BUFFER_SIZE`
pub const STDIO_DEFAULT_MAX_BUFFER_SIZE: usize = 10 * 1024 * 1024;
/// `close()` 里每一段等待的上限。
const CLOSE_GRACE: Duration = Duration::from_millis(2000);

/// stdio 传输。
pub struct StdioTransport {
    command: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    events: EventSender,
    stdin: Mutex<Option<tokio::process::ChildStdin>>,
    /// `close()` 触发后唤醒「等子进程退出」的任务。
    kill_signal: Arc<Notify>,
    started: AtomicBool,
    closed: Arc<AtomicBool>,
}

impl StdioTransport {
    pub fn new(
        command: impl Into<String>,
        args: Vec<String>,
        env: Vec<(String, String)>,
        events: EventSender,
    ) -> Self {
        Self {
            command: command.into(),
            args,
            env,
            events,
            stdin: Mutex::new(None),
            kill_signal: Arc::new(Notify::new()),
            started: AtomicBool::new(false),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn emit_close_once(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.events.send(TransportEvent::Close);
        }
    }
}

impl Transport for StdioTransport {
    fn start<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            if self.started.swap(true, Ordering::SeqCst) {
                return Err(McpFailure::plain(
                    "StdioClientTransport already started! If using Client class, note that connect() calls start() automatically.",
                ));
            }
            let mut command = tokio::process::Command::new(&self.command);
            command
                .args(&self.args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                // Node 的 `stderr ?? 'inherit'`：子进程 stderr 直接落到父进程
                .stderr(Stdio::inherit());
            for (key, value) in &self.env {
                command.env(key, value);
            }
            #[cfg(windows)]
            {
                // CREATE_NO_WINDOW：等价于 Node 的 `windowsHide: true`
                command.creation_flags(0x0800_0000);
            }

            let mut process = command.spawn().map_err(|error| {
                // Node / cross-spawn 的 spawn 失败文案：`spawn <command> ENOENT`
                if error.kind() == std::io::ErrorKind::NotFound {
                    McpFailure::plain(format!("spawn {} ENOENT", self.command))
                } else {
                    McpFailure::plain(format!("spawn {} {}", self.command, error))
                }
            })?;

            let stdin = process.stdin.take();
            let stdout = process
                .stdout
                .take()
                .ok_or_else(|| McpFailure::plain("stdio child has no stdout"))?;
            *self.stdin.lock().await = stdin;

            // ---- 读任务：按 `\n` 分行，逐行 parse + 严格分类 ----
            let events = self.events.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                let mut pending: Vec<u8> = Vec::new();
                loop {
                    let mut chunk = Vec::new();
                    match reader.read_until(b'\n', &mut chunk).await {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(error) => {
                            let _ = events
                                .send(TransportEvent::Error(McpFailure::plain(error.to_string())));
                            break;
                        }
                    }
                    pending.extend_from_slice(&chunk);
                    if pending.len() > STDIO_DEFAULT_MAX_BUFFER_SIZE {
                        pending.clear();
                        let _ = events.send(TransportEvent::Error(McpFailure::plain(format!(
                            "ReadBuffer exceeded maximum size of {STDIO_DEFAULT_MAX_BUFFER_SIZE} bytes"
                        ))));
                        break;
                    }
                    let mut cursor = 0;
                    while let Some(offset) =
                        pending[cursor..].iter().position(|byte| *byte == b'\n')
                    {
                        let end = cursor + offset;
                        let line_end = if end > cursor && pending[end - 1] == b'\r' {
                            end - 1
                        } else {
                            end
                        };
                        let text = String::from_utf8_lossy(&pending[cursor..line_end]).into_owned();
                        cursor = end + 1;
                        match serde_json::from_str::<Value>(&text) {
                            Ok(value) if !matches!(classify(&value), Incoming::Unknown) => {
                                let _ = events.send(TransportEvent::Message(value));
                            }
                            Ok(_) => {
                                // SDK 在 `deserializeMessage` 里就抛了（严格 union 不通过）
                                let _ = events.send(TransportEvent::Error(McpFailure::plain(
                                    format!("Unknown message type: {text}"),
                                )));
                            }
                            Err(error) => {
                                let _ = events.send(TransportEvent::Error(McpFailure::plain(
                                    error.to_string(),
                                )));
                            }
                        }
                    }
                    pending.drain(..cursor);
                }
            });

            // ---- 等待任务：进程退出（或被 close 触发 kill）→ 发 Close ----
            let events = self.events.clone();
            let closed = self.closed.clone();
            let kill_signal = self.kill_signal.clone();
            tokio::spawn(async move {
                let notified = kill_signal.notified();
                tokio::pin!(notified);
                tokio::select! {
                    _ = process.wait() => {}
                    _ = &mut notified => {
                        if tokio::time::timeout(CLOSE_GRACE, process.wait()).await.is_err() {
                            let _ = process.kill().await;
                            if tokio::time::timeout(CLOSE_GRACE, process.wait()).await.is_err() {
                                let _ = process.kill().await;
                            }
                        }
                    }
                }
                if !closed.swap(true, Ordering::SeqCst) {
                    let _ = events.send(TransportEvent::Close);
                }
            });

            Ok(())
        })
    }

    fn send<'a>(&'a self, message: Value) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            let mut guard = self.stdin.lock().await;
            let stdin = guard
                .as_mut()
                .ok_or_else(|| McpFailure::plain("Not connected"))?;
            let mut line = serde_json::to_string(&message).map_err(|error| {
                McpFailure::plain(format!("failed to serialize message: {error}"))
            })?;
            line.push('\n');
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|error| McpFailure::plain(error.to_string()))?;
            stdin
                .flush()
                .await
                .map_err(|error| McpFailure::plain(error.to_string()))?;
            Ok(())
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // Node：先 `stdin.end()`，再按 2s / 2s 两段等，最后才 kill
            let stdin = self.stdin.lock().await.take();
            drop(stdin);
            if !self.started.load(Ordering::SeqCst) {
                // 从没起过进程：Node 的 `close()` 什么都不发
                return;
            }
            self.kill_signal.notify_one();
            // 给等待任务时间把 Node 的两段收尾走完（最多约 4.5s，与 mcp.ts 的 3s 兜底同量级）
            for _ in 0..180 {
                if self.closed.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            self.emit_close_once();
        })
    }
}
