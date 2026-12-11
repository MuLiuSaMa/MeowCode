//! stdio JSON-RPC 连接（对齐 `src/lsp/client.ts`）。
//!
//! 同一套请求/超时/进程生命周期适配 LSP（`Content-Length` 分帧）与 tsserver（换行分隔输入、
//! 分帧输出）。共享 server 不因单个请求取消而结束；只有 `dispose` / 进程退出才收尾。

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};

use crate::abort::AbortSignal;
use crate::framing::{FrameError, FrameParser, encode_frame};
use crate::js::{to_node_json_string, utf16_suffix};
use crate::types::LspUnavailableError;

/// stderr 尾部保留的字符数（Node 的 `slice(-8192)`）。
const STDERR_TAIL: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcProtocol {
    JsonRpc,
    TsServer,
}

/// JSON-RPC 层的错误（`class RpcError`）。
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub message: String,
    pub code: Option<i64>,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            data: None,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// 连接层对外的错误：要么是 RPC 错误，要么是「语言服务不可用」（spawn 失败）。
#[derive(Debug, Clone, PartialEq)]
pub enum LspError {
    Unavailable(LspUnavailableError),
    Rpc(RpcError),
    /// manager / withTimeout 这一层自己造的错误。
    Other(String),
}

impl LspError {
    pub fn message(&self) -> &str {
        match self {
            LspError::Unavailable(error) => &error.message,
            LspError::Rpc(error) => &error.message,
            LspError::Other(message) => message,
        }
    }

    pub fn is_unavailable(&self) -> bool {
        matches!(self, LspError::Unavailable(_))
    }
}

impl std::fmt::Display for LspError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for LspError {}

impl From<RpcError> for LspError {
    fn from(error: RpcError) -> Self {
        LspError::Rpc(error)
    }
}

impl From<LspUnavailableError> for LspError {
    fn from(error: LspUnavailableError) -> Self {
        LspError::Unavailable(error)
    }
}

pub type RequestHandler =
    Arc<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static>;
pub type NotificationHandler = Arc<dyn Fn(&str, &Value) + Send + Sync + 'static>;
pub type ExitHandler = Arc<dyn Fn(Option<i32>, Option<String>) + Send + Sync + 'static>;

pub struct RpcOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub protocol: RpcProtocol,
    pub env: Option<Vec<(String, String)>>,
    pub on_request: Option<RequestHandler>,
    pub on_notification: Option<NotificationHandler>,
    pub on_exit: Option<ExitHandler>,
}

#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    pub timeout_ms: Option<u64>,
    pub signal: Option<AbortSignal>,
}

type PendingSender = oneshot::Sender<Result<Value, RpcError>>;

struct Inner {
    options: RpcOptions,
    pid: std::sync::OnceLock<Option<u32>>,
    stdin: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    pending: Mutex<HashMap<u64, PendingSender>>,
    next_id: AtomicU64,
    disposed: AtomicBool,
    exited: AtomicBool,
    spawn_error: Mutex<Option<LspUnavailableError>>,
    stderr_tail: Mutex<String>,
    kill: watch::Sender<bool>,
}

impl Inner {
    fn set_stderr(&self, text: &str) {
        let mut tail = self.stderr_tail.lock().expect("stderr 锁");
        let combined = format!("{tail}{text}");
        *tail = utf16_suffix(&combined, STDERR_TAIL);
    }

    fn append_protocol(&self, message: &str) {
        let mut tail = self.stderr_tail.lock().expect("stderr 锁");
        let combined = format!("{tail}\n[protocol] {message}");
        *tail = utf16_suffix(&combined, STDERR_TAIL);
    }

    fn append_write_error(&self, message: &str) {
        let mut tail = self.stderr_tail.lock().expect("stderr 锁");
        let combined = format!("{tail}\n[write] {message}");
        *tail = utf16_suffix(&combined, STDERR_TAIL);
    }

    fn settle(&self, id: u64) -> Option<PendingSender> {
        self.pending.lock().expect("pending 锁").remove(&id)
    }

    fn reject_all(&self, error: RpcError) {
        let mut pending = self.pending.lock().expect("pending 锁");
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(error.clone()));
        }
    }

    fn write(&self, payload: &Value) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        if self.spawn_error.lock().expect("spawn_error 锁").is_some() {
            return;
        }
        let data = match self.options.protocol {
            // tsserver 的输入是换行分隔 JSON；输出仍是 Content-Length 帧（与 VS Code 一致）。
            RpcProtocol::TsServer => format!("{}\n", to_node_json_string(payload)).into_bytes(),
            RpcProtocol::JsonRpc => encode_frame(payload),
        };
        let guard = self.stdin.lock().expect("stdin 锁");
        if let Some(sender) = guard.as_ref() {
            if sender.send(data).is_err() {
                self.append_write_error("stdin is closed");
            }
        }
    }

    fn handle_message(&self, message: Value) {
        if let Value::Array(items) = message {
            for item in items {
                self.handle_message(item);
            }
            return;
        }
        if !message.is_object() {
            return;
        }
        match self.options.protocol {
            RpcProtocol::TsServer => self.handle_tsserver_message(&message),
            RpcProtocol::JsonRpc => self.handle_jsonrpc_message(&message),
        }
    }

    fn handle_tsserver_message(&self, message: &Value) {
        let kind = message.get("type").and_then(Value::as_str);
        if kind == Some("response") {
            let Some(id) = number_id(message.get("request_seq")) else {
                return;
            };
            let Some(pending) = self.settle(id) else {
                return;
            };
            if message.get("success") == Some(&Value::Bool(false)) {
                let text = message
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("tsserver request failed.");
                let _ = pending.send(Err(RpcError::new(text)));
                return;
            }
            let _ = pending.send(Ok(message.get("body").cloned().unwrap_or(Value::Null)));
            return;
        }
        if kind == Some("event") {
            if let Some(event) = message.get("event").and_then(Value::as_str) {
                if let Some(handler) = &self.options.on_notification {
                    handler(event, message.get("body").unwrap_or(&Value::Null));
                }
            }
        }
    }

    fn handle_jsonrpc_message(&self, message: &Value) {
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            let id = message.get("id");
            let has_id = !matches!(id, None | Some(Value::Null));
            if has_id {
                self.answer_server_request(method, message);
                return;
            }
            if let Some(handler) = &self.options.on_notification {
                handler(method, message.get("params").unwrap_or(&Value::Null));
            }
            return;
        }

        let id = message.get("id");
        if matches!(id, None | Some(Value::Null)) {
            return;
        }
        let Some(numeric) = number_id(id) else {
            return;
        };
        let Some(pending) = self.settle(numeric) else {
            return;
        };
        if let Some(error) = message.get("error").filter(|value| is_truthy(value)) {
            let text = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Language server error.");
            let _ = pending.send(Err(RpcError {
                message: text.to_owned(),
                code: error.get("code").and_then(Value::as_i64),
                data: error.get("data").cloned(),
            }));
            return;
        }
        let _ = pending.send(Ok(message.get("result").cloned().unwrap_or(Value::Null)));
    }

    fn answer_server_request(&self, method: &str, message: &Value) {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let outcome = match &self.options.on_request {
            Some(handler) => handler(method, &params),
            // Node：`onRequest?.(...) ?? null`，没有处理器时回 null。
            None => Ok(Value::Null),
        };
        match outcome {
            Ok(result) => {
                let mut payload = Map::new();
                payload.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
                payload.insert("id".to_owned(), id);
                payload.insert("result".to_owned(), result);
                self.write(&Value::Object(payload));
            }
            Err(text) => {
                let mut error = Map::new();
                error.insert("code".to_owned(), Value::Number((-32603).into()));
                error.insert("message".to_owned(), Value::String(text));
                let mut payload = Map::new();
                payload.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
                payload.insert("id".to_owned(), id);
                payload.insert("error".to_owned(), Value::Object(error));
                self.write(&Value::Object(payload));
            }
        }
    }
}

/// `Number(value)` 当请求号用：数字、整数字符串都可以，其它一律算 NaN（查不到 pending）。
fn number_id(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => {
            if let Some(unsigned) = number.as_u64() {
                Some(unsigned)
            } else if let Some(signed) = number.as_i64() {
                u64::try_from(signed).ok()
            } else {
                number
                    .as_f64()
                    .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                    .map(|f| f as u64)
            }
        }
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    }
}

/// JS 真值判定（`if (message.error)`）。
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_none_or(|f| f != 0.0 && !f.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[derive(Clone)]
pub struct RpcConnection {
    inner: Arc<Inner>,
}

impl RpcConnection {
    /// 拉起语言服务器并接好三条管道。
    ///
    /// Node 的 `spawn` 失败是异步 `error` 事件而不是同步抛错，所以这里也返回一个「带
    /// spawn_error 的连接」：后续 `request` 会以同一个错误拒绝。命令串本身非法（NUL）时
    /// 才按 Node 的同步抛错返回 `Err`。
    pub fn spawn(options: RpcOptions) -> Result<Self, LspUnavailableError> {
        let (kill, _) = watch::channel(false);
        let inner = Arc::new(Inner {
            pid: std::sync::OnceLock::new(),
            stdin: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            disposed: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            spawn_error: Mutex::new(None),
            stderr_tail: Mutex::new(String::new()),
            kill,
            options,
        });

        let mut command = build_command(&inner.options)?;
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let unavailable = if error.kind() == std::io::ErrorKind::NotFound {
                    LspUnavailableError::new(format!(
                        "Language server command not found: {}",
                        inner.options.command
                    ))
                } else {
                    LspUnavailableError::new(error.to_string())
                };
                *inner.spawn_error.lock().expect("spawn_error 锁") = Some(unavailable);
                return Ok(Self { inner });
            }
        };

        let pid = child.id();
        let _ = inner.pid.set(pid);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let connection = Self {
            inner: Arc::clone(&inner),
        };

        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        *inner.stdin.lock().expect("stdin 锁") = Some(stdin_tx);

        if let Some(stdin) = stdin {
            let inner_for_writer = Arc::clone(&inner);
            tokio::spawn(async move {
                let mut stdin = stdin;
                let mut receiver = stdin_rx;
                while let Some(data) = receiver.recv().await {
                    if stdin.write_all(&data).await.is_err() {
                        inner_for_writer.append_write_error("write EPIPE");
                        break;
                    }
                    let _ = stdin.flush().await;
                }
            });
        }

        if let Some(stdout) = stdout {
            let inner_for_reader = Arc::clone(&inner);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                let mut chunk = vec![0u8; 64 * 1024];
                let mut parser = FrameParser::new(
                    {
                        let inner = Arc::clone(&inner_for_reader);
                        move |message| inner.handle_message(message)
                    },
                    {
                        let inner = Arc::clone(&inner_for_reader);
                        move |error: FrameError| inner.append_protocol(&error.message)
                    },
                );
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(read) => parser.feed(&chunk[..read]),
                        Err(error) => {
                            inner_for_reader.append_protocol(&error.to_string());
                            break;
                        }
                    }
                }
            });
        }

        if let Some(stderr) = stderr {
            let inner_for_stderr = Arc::clone(&inner);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut chunk = vec![0u8; 8 * 1024];
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(read) => {
                            let text = String::from_utf8_lossy(&chunk[..read]).into_owned();
                            inner_for_stderr.set_stderr(&text);
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        // 退出监视任务独占 Child：dispose 只发信号，杀进程由它执行（否则拿不到 &mut Child）。
        let inner_for_exit = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut kill_rx = inner_for_exit.kill.subscribe();
            let status = loop {
                tokio::select! {
                    status = child.wait() => break status,
                    _ = kill_rx.changed() => {
                        if *kill_rx.borrow() {
                            let _ = child.start_kill();
                        }
                    }
                }
            };

            inner_for_exit.exited.store(true, Ordering::SeqCst);
            let (code, signal) = match &status {
                Ok(status) => (status.code(), exit_signal(status)),
                Err(_) => (None, None),
            };
            let label = match (code, &signal) {
                (Some(code), _) => code.to_string(),
                (None, Some(signal)) => signal.clone(),
                _ => "unknown".to_owned(),
            };
            inner_for_exit.reject_all(RpcError::new(format!("Language server exited ({label}).")));
            inner_for_exit.disposed.store(true, Ordering::SeqCst);
            if let Some(handler) = &inner_for_exit.options.on_exit {
                handler(code, signal);
            }
        });

        Ok(connection)
    }

    pub fn pid(&self) -> Option<u32> {
        self.inner.pid.get().copied().flatten()
    }

    pub fn stderr(&self) -> String {
        self.inner.stderr_tail.lock().expect("stderr 锁").clone()
    }

    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        options: RequestOptions,
    ) -> Result<Value, LspError> {
        if self.inner.disposed.load(Ordering::SeqCst) {
            return Err(LspError::Rpc(RpcError::new(
                "Language server connection is closed.",
            )));
        }
        if let Some(error) = self
            .inner
            .spawn_error
            .lock()
            .expect("spawn_error 锁")
            .clone()
        {
            return Err(LspError::Unavailable(error));
        }

        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let timeout_ms = options.timeout_ms.unwrap_or(10_000);

        // 已取消的 signal：直接拒绝，且不写报文（Node 也不写）。
        if let Some(signal) = &options.signal {
            if signal.is_aborted() {
                return Err(LspError::Rpc(RpcError::new(format!(
                    "Language server request aborted: {method}"
                ))));
            }
        }

        let (sender, receiver) = oneshot::channel();
        self.inner
            .pending
            .lock()
            .expect("pending 锁")
            .insert(id, sender);

        let payload = match self.inner.options.protocol {
            RpcProtocol::TsServer => {
                let mut map = Map::new();
                map.insert("seq".to_owned(), Value::Number(id.into()));
                map.insert("type".to_owned(), Value::String("request".to_owned()));
                map.insert("command".to_owned(), Value::String(method.to_owned()));
                map.insert(
                    "arguments".to_owned(),
                    params.unwrap_or(Value::Object(Map::new())),
                );
                Value::Object(map)
            }
            RpcProtocol::JsonRpc => {
                let mut map = Map::new();
                map.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
                map.insert("id".to_owned(), Value::Number(id.into()));
                map.insert("method".to_owned(), Value::String(method.to_owned()));
                if let Some(params) = params {
                    map.insert("params".to_owned(), params);
                }
                Value::Object(map)
            }
        };
        self.inner.write(&payload);

        let timeout = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms));
        tokio::pin!(timeout);
        // 没有 signal 时这一支永远挂起，超时与响应照常竞争。
        let abort = async {
            match &options.signal {
                Some(signal) => signal.wait().await,
                None => std::future::pending::<()>().await,
            }
        };

        enum Outcome {
            Response(Result<Result<Value, RpcError>, oneshot::error::RecvError>),
            Timeout,
            Aborted,
        }

        let outcome = tokio::select! {
            result = receiver => Outcome::Response(result),
            _ = &mut timeout => Outcome::Timeout,
            _ = abort => Outcome::Aborted,
        };

        match outcome {
            Outcome::Response(Ok(result)) => result.map_err(LspError::Rpc),
            Outcome::Response(Err(_dropped)) => Err(LspError::Rpc(RpcError::new(
                "Language server connection closed.",
            ))),
            Outcome::Timeout => {
                self.inner.pending.lock().expect("pending 锁").remove(&id);
                Err(LspError::Rpc(RpcError::new(format!(
                    "Language server request timed out: {method}"
                ))))
            }
            Outcome::Aborted => {
                self.inner.pending.lock().expect("pending 锁").remove(&id);
                Err(LspError::Rpc(RpcError::new(format!(
                    "Language server request aborted: {method}"
                ))))
            }
        }
    }

    pub fn notify(&self, method: &str, params: Option<Value>) {
        if self.inner.disposed.load(Ordering::SeqCst)
            || self.inner.options.protocol == RpcProtocol::TsServer
        {
            return;
        }
        let mut map = Map::new();
        map.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        map.insert("method".to_owned(), Value::String(method.to_owned()));
        if let Some(params) = params {
            map.insert("params".to_owned(), params);
        }
        self.inner.write(&Value::Object(map));
    }

    pub fn dispose(&self) {
        if self.inner.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner
            .reject_all(RpcError::new("Language server connection closed."));
        kill_tree(&self.inner);
    }
}

/// `killTree`：Windows 上用 `taskkill /T /F` 杀整棵进程树（Node 也是这样），其余平台 SIGKILL。
fn kill_tree(inner: &Arc<Inner>) {
    if inner.exited.load(Ordering::SeqCst) {
        return;
    }
    if cfg!(windows) {
        if let Some(pid) = inner.pid.get().copied().flatten() {
            let mut command = Command::new("taskkill");
            command
                .args(["/pid", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            hide_window(&mut command);
            // Node 用 `.unref()`：不等它结束。
            let _ = command.spawn();
        }
    }
    // 真正的强杀交给退出监视任务（它独占 Child）。
    inner.kill.send_replace(true);
}

fn build_command(options: &RpcOptions) -> Result<Command, LspUnavailableError> {
    let mut command = if cfg!(windows) && is_windows_script(&options.command) {
        // .cmd / .bat 必须经 cmd.exe：Node 拼的是 `cmd /d /s /c "<cmd> <args>"`。
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
        let mut line = quote_for_cmd(&options.command);
        for arg in &options.args {
            line.push(' ');
            line.push_str(&quote_for_cmd(arg));
        }
        let mut command = Command::new(comspec);
        command.args(["/d", "/s", "/c", &line]);
        command
    } else {
        let mut command = Command::new(&options.command);
        command.args(&options.args);
        command
    };

    command
        .current_dir(&options.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 子进程默认继承父环境，等价于 Node 的 `{ ...process.env, ...options.env }`。
    if let Some(env) = &options.env {
        for (key, value) in env {
            command.env(key, value);
        }
    }
    hide_window(&mut command);
    Ok(command)
}

fn is_windows_script(command: &str) -> bool {
    let lower = command.to_lowercase();
    lower.ends_with(".cmd") || lower.ends_with(".bat")
}

fn quote_for_cmd(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\\\""))
}

#[cfg(windows)]
fn hide_window(command: &mut Command) {
    // CREATE_NO_WINDOW：等价于 Node 的 `windowsHide: true`（tokio 的 Command 自带这个方法）。
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut Command) {}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|signal| signal.to_string())
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<String> {
    None
}
