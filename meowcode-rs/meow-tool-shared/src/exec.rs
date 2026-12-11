//! 动态工具的宿主级超时与 `executeTool` 的分发骨架
//! （对齐 `src/agent/tools.ts` 的 `executeDynamicTool` / `executeTool`）。
//!
//! 内置工具不经过宿主级超时——超时由各自实现负责，避免写操作被「假失败真写入」。
//! 这里只负责动态工具（MCP / 插件）：它们接收 AbortSignal，所以可以真中断。
//!
//! 分发顺序（钉死）：动态工具 → retired → `tool_search` → 内置 → `Unknown tool: <name>`。
//! 具体内置工具的 case 不在本 crate：调用方通过 [`BuiltinTools`] 注入。

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::jsutil::js_string_of;
use crate::registry::{DynamicTool, DynamicToolRegistry};
use crate::search::search_dynamic_tools;
use crate::shape::truncate_with_spill;
use crate::tool_result::ToolResult;

/// 工具抛出的值。`Error` 与非 `Error` 在 `executeTool` 的 catch 里走两条不同的分支：
/// `error instanceof Error ? error.message : String(error)`。
#[derive(Debug, Clone, PartialEq)]
pub enum Thrown {
    /// `new Error(message)`
    Error { message: String },
    /// 任何非 Error 的抛出值；`text` 是 `String(value)` 的结果。
    Other { text: String },
}

impl Thrown {
    /// fixture / 动态工具的抛出值 → `Thrown`；`{ "__error": "msg" }` 表示 `new Error(msg)`。
    pub fn from_value(value: &Value) -> Self {
        if let Some(message) = value
            .as_object()
            .and_then(|map| map.get("__error"))
            .and_then(Value::as_str)
        {
            return Thrown::Error {
                message: message.to_owned(),
            };
        }
        Thrown::Other {
            text: js_string_of(Some(value)),
        }
    }

    /// `executeTool` catch 里的 `output`。
    pub fn describe(&self) -> String {
        match self {
            Thrown::Error { message } => message.clone(),
            Thrown::Other { text } => text.clone(),
        }
    }

    /// `String(error)`（`AbortSignal.reason` 的字符串形态要用）。
    pub fn to_js_string(&self) -> String {
        match self {
            Thrown::Error { message } => format!("Error: {message}"),
            Thrown::Other { text } => text.clone(),
        }
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            Thrown::Error { message } => Some(message),
            Thrown::Other { .. } => None,
        }
    }
}

/// `AbortController.abort(reason)` 的 reason。
#[derive(Debug, Clone, PartialEq)]
pub enum AbortReason {
    /// `abort()` 无参：DOMException `AbortError`。
    Default,
    Value(Thrown),
}

impl AbortReason {
    pub fn to_js_string(&self) -> String {
        match self {
            AbortReason::Default => "AbortError: This operation was aborted".to_owned(),
            AbortReason::Value(value) => value.to_js_string(),
        }
    }

    pub fn message(&self) -> Option<String> {
        match self {
            AbortReason::Default => Some("This operation was aborted".to_owned()),
            AbortReason::Value(value) => value.message().map(str::to_owned),
        }
    }
}

#[derive(Debug)]
struct AbortInner {
    reason: Mutex<Option<AbortReason>>,
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
}

/// `AbortSignal`：可克隆、可跨任务共享；`abort` 幂等（Node 的语义）。
#[derive(Debug, Clone)]
pub struct AbortSignal {
    inner: Arc<AbortInner>,
}

impl Default for AbortSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl AbortSignal {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            inner: Arc::new(AbortInner {
                reason: Mutex::new(None),
                tx,
                rx,
            }),
        }
    }

    /// `controller.abort(reason)`；`None` 表示无参（DOMException AbortError）。
    ///
    /// 父 signal 的 reason 原样传给子 signal（`controller.abort(parent?.reason)`），
    /// 所以这里收 [`AbortReason`] 而不是 [`Thrown`]——默认的 DOMException 不能被压成普通值，
    /// 否则子 signal 的 `reason.message` 会丢。
    pub fn abort(&self, reason: Option<AbortReason>) {
        let mut slot = self.inner.reason.lock().expect("abort reason 锁不应中毒");
        if slot.is_some() {
            return;
        }
        *slot = Some(reason.unwrap_or(AbortReason::Default));
        drop(slot);
        let _ = self.inner.tx.send(true);
    }

    pub fn aborted(&self) -> bool {
        *self.inner.rx.borrow()
    }

    /// 未 abort 时回 `None`（对应 `signal.reason === undefined`）。
    pub fn reason(&self) -> Option<AbortReason> {
        self.inner
            .reason
            .lock()
            .expect("abort reason 锁不应中毒")
            .clone()
    }

    /// 等到 abort（已经 abort 时立即返回）。
    pub async fn wait_aborted(&self) {
        let mut rx = self.inner.rx.clone();
        if *rx.borrow() {
            return;
        }
        // watch 的 `changed()` 在版本落后时立即返回，天然没有丢唤醒的窗口。
        let _ = rx.changed().await;
    }
}

/// `ToolRunOptions` 中动态工具能观察到的部分。
///
/// 只放动态 / 共享层真正会读的字段：`webSearch` / `webFetch` / `jobs` / `hostToolBridge` 等
/// 是内置工具的入参，留在各自的工具 crate 里。`Option` 表示「调用方没给这个键」——
/// `{ ...options, signal }` 的展开语义要求键序与缺省都原样传给动态工具。
#[derive(Debug, Clone, Default)]
pub struct ToolRunOptions {
    /// 完全访问：允许工作区外的绝对路径。
    pub allow_outside_workspace: Option<bool>,
    /// 用户显式附加的根（工作区外也可读；只传给只读工具）。
    pub extra_read_roots: Option<Vec<String>>,
    /// `run_command` 的单次沙箱覆盖。
    pub sandbox: Option<String>,
    /// 当前模型是否接受图片。
    pub vision: Option<bool>,
    pub signal: Option<AbortSignal>,
}

impl ToolRunOptions {
    /// `Object.keys(options).sort()`（fixture 钉的就是这个）。
    pub fn option_keys(&self) -> Vec<&'static str> {
        let mut keys: Vec<&'static str> = Vec::new();
        if self.allow_outside_workspace.is_some() {
            keys.push("allowOutsideWorkspace");
        }
        if self.extra_read_roots.is_some() {
            keys.push("extraReadRoots");
        }
        if self.sandbox.is_some() {
            keys.push("sandbox");
        }
        if self.vision.is_some() {
            keys.push("vision");
        }
        if self.signal.is_some() {
            keys.push("signal");
        }
        keys.sort_unstable();
        keys
    }
}

/// 内置工具的注入点。返回 `None` 表示「这个名字不是内置工具」，
/// 分发骨架据此落到 `Unknown tool: <name>`。
pub type BuiltinFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Option<Result<ToolResult, Thrown>>> + Send + 'a>,
>;

pub trait BuiltinTools: Send + Sync {
    fn execute<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
        workspace: &'a Path,
        options: ToolRunOptions,
    ) -> BuiltinFuture<'a>;
}

/// 没有任何内置工具的实现（契约测试与纯动态场景用）。
pub struct NoBuiltinTools;

impl BuiltinTools for NoBuiltinTools {
    fn execute<'a>(
        &'a self,
        _name: &'a str,
        _args: &'a Value,
        _workspace: &'a Path,
        _options: ToolRunOptions,
    ) -> BuiltinFuture<'a> {
        Box::pin(async { None })
    }
}

/// 超时触发后给工具自己的 abort 监听器一个极短的收尾窗口。
///
/// Node 的 `controller.abort(error)` 是同步回调，工具在同一个 tick 里就能看到 reason；
/// 但 `Promise.race` 已经以超时错误定案，所以不能等工具真正返回——
/// 否则「超时」会退化成「等工具自己收尾」（`slow` 这种不理 signal 的工具会白等到底）。
const ABORT_GRACE: Duration = Duration::from_millis(50);

/// `executeDynamicTool`：宿主级超时 + AbortSignal 传播。
pub async fn execute_dynamic_tool(
    name: &str,
    dynamic: &DynamicTool,
    input: Option<&Value>,
    workspace: &Path,
    options: ToolRunOptions,
) -> Result<ToolResult, Thrown> {
    let timeout_ms = dynamic
        .contract
        .as_ref()
        .and_then(|contract| contract.timeout_ms)
        .filter(|value| !value.is_nan() && *value != 0.0 && *value > 0.0);
    let Some(timeout_ms) = timeout_ms else {
        return dynamic.executor.execute(input, workspace, options).await;
    };

    let message = format!(
        "{name} timed out after {}ms",
        meow_context::js::number_to_string(timeout_ms)
    );
    let timeout_error = Thrown::Error {
        message: message.clone(),
    };

    let controller = AbortSignal::new();
    // 父 signal 已 abort → 子 signal 一开始就是 abort 状态，且带上父的 reason。
    let mut propagate = None;
    if let Some(parent) = options.signal.clone() {
        if parent.aborted() {
            controller.abort(parent.reason());
        } else {
            let child = controller.clone();
            propagate = Some(tokio::spawn(async move {
                parent.wait_aborted().await;
                child.abort(parent.reason());
            }));
        }
    }

    let mut child_options = options.clone();
    child_options.signal = Some(controller.clone());
    let mut execution = Box::pin(dynamic.executor.execute(input, workspace, child_options));
    let mut timer = Box::pin(tokio::time::sleep(Duration::from_secs_f64(
        timeout_ms / 1000.0,
    )));

    let mut timed_out = false;
    let outcome = loop {
        tokio::select! {
            result = &mut execution => break Some(result),
            _ = &mut timer, if !timed_out => {
                timed_out = true;
                controller.abort(Some(AbortReason::Value(timeout_error.clone())));
            }
        }
    };

    if let Some(handle) = propagate {
        handle.abort();
    }
    if timed_out {
        // 让工具自己的监听器看到 reason（Node 的 abort 回调是同步的），但不等它真正返回。
        // 执行体已经跑完时不能再 poll（`async fn` resumed after completion）。
        if outcome.is_none() {
            let _ = tokio::time::timeout(ABORT_GRACE, &mut execution).await;
        }
        // abort 会先让工具自己的监听器抛错，这里统一归一到超时原因
        return Err(timeout_error);
    }
    outcome.expect("未超时时一定拿到了执行结果")
}

/// `executeTool(name, input, workspace, options)` 的分发骨架。
///
/// 顺序钉死：动态工具 → retired → `tool_search` → 内置 → `Unknown tool`。
/// 任何一步抛错都归一成 `{ output: message, ok: false }`（非 Error 走 `String(error)`）。
pub async fn execute_tool(
    registry: &mut DynamicToolRegistry,
    builtin: &dyn BuiltinTools,
    name: &str,
    input: Option<&Value>,
    workspace: &Path,
    options: ToolRunOptions,
) -> ToolResult {
    // `const args = (input ?? {}) as Record<string, unknown>`：null / undefined 归一成空对象，
    // 但动态工具拿到的仍是**原样的 input**。
    let args = match input {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value) => value.clone(),
    };
    let outcome: Result<ToolResult, Thrown> = async {
        if let Some(dynamic) = registry.get(name) {
            let result = execute_dynamic_tool(name, &dynamic, input, workspace, options).await?;
            let shaped = truncate_with_spill(workspace, name, result.output(), None);
            let mut merged = result.with("output", Value::String(shaped.output));
            merged = merged.with("truncated", Value::Bool(shaped.truncated));
            if let Some(spilled) = shaped.spilled {
                merged = merged.with("spilled", Value::String(spilled));
            }
            return Ok(merged);
        }
        if registry.is_retired(name) {
            return Ok(ToolResult::new(
                &format!(
                    "Tool \"{name}\" is temporarily unavailable (its MCP server disconnected or was removed). Retry later or use another tool."
                ),
                false,
            ));
        }
        if name == "tool_search" {
            return Ok(search_dynamic_tools(registry, &args));
        }
        match builtin.execute(name, &args, workspace, options).await {
            Some(Ok(result)) => return Ok(result),
            Some(Err(thrown)) => return Err(thrown),
            // `None` = 这个名字不是内置工具，落到下面的 Unknown tool。
            None => {}
        }
        Ok(ToolResult::new(&format!("Unknown tool: {name}"), false))
    }
    .await;
    match outcome {
        Ok(result) => result,
        Err(thrown) => ToolResult::new(&thrown.describe(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn thrown_describes_errors_by_message_and_others_by_string() {
        assert_eq!(
            Thrown::from_value(&json!({ "__error": "boom" })).describe(),
            "boom"
        );
        assert_eq!(
            Thrown::from_value(&json!({ "__error": "boom" })).to_js_string(),
            "Error: boom"
        );
        assert_eq!(Thrown::from_value(&json!(42)).describe(), "42");
        assert_eq!(Thrown::from_value(&json!(null)).describe(), "null");
        assert_eq!(Thrown::from_value(&json!([1, null, 2])).describe(), "1,,2");
        assert_eq!(
            Thrown::from_value(&json!({ "a": 1 })).describe(),
            "[object Object]"
        );
    }

    #[test]
    fn abort_reason_matches_dom_exception_and_error_strings() {
        assert_eq!(
            AbortReason::Default.to_js_string(),
            "AbortError: This operation was aborted"
        );
        assert_eq!(
            AbortReason::Default.message().as_deref(),
            Some("This operation was aborted")
        );
        assert_eq!(
            AbortReason::Value(Thrown::Error {
                message: "x".into()
            })
            .to_js_string(),
            "Error: x"
        );
    }

    #[tokio::test]
    async fn abort_is_idempotent_and_wakes_waiters() {
        let signal = AbortSignal::new();
        assert!(!signal.aborted());
        assert!(signal.reason().is_none());
        let waiter = signal.clone();
        let handle = tokio::spawn(async move { waiter.wait_aborted().await });
        signal.abort(Some(AbortReason::Value(Thrown::Error {
            message: "first".into(),
        })));
        signal.abort(Some(AbortReason::Value(Thrown::Error {
            message: "second".into(),
        })));
        handle.await.unwrap();
        assert!(signal.aborted());
        assert_eq!(signal.reason().unwrap().message().as_deref(), Some("first"));
    }

    #[test]
    fn option_keys_are_sorted_and_omit_absent_fields() {
        let mut options = ToolRunOptions::default();
        assert!(options.option_keys().is_empty());
        options.vision = Some(true);
        options.sandbox = Some("bypass".into());
        options.allow_outside_workspace = Some(false);
        assert_eq!(
            options.option_keys(),
            vec!["allowOutsideWorkspace", "sandbox", "vision"]
        );
    }
}
