//! 工具分发与批调度（对齐 `src/agent/agent-loop.ts` 的批次分派 + `tool-contract.ts` 的并发判定）。
//!
//! 规则（与 Node 逐条对齐）：
//! - 一批里**全部**是只读工具 → `Promise.all` 语义并发执行，结果按调用顺序回填；
//! - 否则按顺序串行，写操作之间不重叠；
//! - `task`（子 Agent）先于其它工具启动，但结果最后回填——这一层只做占位，子 Agent 编排由宿主实现；
//! - 回合被中止后，剩余调用不再执行，但必须补一条配对的 tool 结果（`Tool call not executed: the turn was aborted.`）。

use std::path::PathBuf;
use std::sync::Mutex;

use meow_tool_read::{ReadState, ToolResult};
use serde_json::Value;

/// 一次工具调用（流式结束后闭合的形态）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallInput {
    pub id: String,
    pub name: String,
    /// 模型给的参数字符串（通常是 JSON 文本，可能畸形）
    pub arguments: String,
}

/// 工具执行结果（`executeTool` 的 `{ output, ok }` + 图片等附加块）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
    /// 附带的图片（`images`）与文档（`documents`），序列化进 tool 消息
    pub images: Vec<Value>,
    pub documents: Vec<Value>,
    /// 工具返回的视频引用（`show_video`）：只有路径与元数据，不带字节。
    pub videos: Vec<Value>,
    /// `run_command` 被写沙箱拒绝的证据（`ToolResult.sandboxDenial`）；只用于
    /// [`crate::sandbox_escape`] 判定要不要问一次「出沙箱重试」，不进模型可见输出。
    pub sandbox_denial: Option<meow_sandbox::types::SandboxDenial>,
}

impl ToolOutcome {
    pub fn text(output: impl Into<String>, ok: bool) -> Self {
        Self {
            ok,
            output: output.into(),
            images: Vec::new(),
            documents: Vec::new(),
            videos: Vec::new(),
            sandbox_denial: None,
        }
    }

    pub fn text_ok(output: impl Into<String>) -> Self {
        Self::text(output, true)
    }

    pub fn text_fail(output: impl Into<String>) -> Self {
        Self::text(output, false)
    }

    /// 带上沙箱拒绝证据（`run_command` 的适配层用）。
    pub fn with_denial(mut self, denial: Option<meow_sandbox::types::SandboxDenial>) -> Self {
        self.sandbox_denial = denial;
        self
    }
}

/// 桥接审批（`run_code` 子调用）留下的待回写日志记录。
///
/// 对应 Node 在 `runCodeHostTool` 里成对调用的 `appendApprovalRequested` /
/// `appendApproval`（`runtime.ts:8556/8563`）：宿主 runner 拿不到 `SessionStore`，
/// 所以先排队，由 [`crate::turn`] 在 `execute` 返回后收割并落盘。
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalLogRecord {
    /// `appendApprovalRequested`：`{ turnId, callId, tool, input, diff? }`。
    Requested {
        call_id: String,
        tool: String,
        input: Value,
        diff: Option<String>,
    },
    /// `appendApproval`：`{ callId, tool, input, approved, turnId, reason? }`。
    Resolved {
        call_id: String,
        tool: String,
        input: Value,
        approved: bool,
        reason: Option<String>,
    },
}

/// 宿主提供的工具执行器。`execute` 需要 `&self`（并发批要跨线程共享）。
pub trait ToolRunner: Sync {
    /// 该工具是否可以进并发批（`isParallelSafe`，覆盖内置与动态工具）。
    fn is_parallel_safe(&self, name: &str) -> bool {
        READ_ONLY_PARALLEL_TOOLS.contains(&name)
    }

    fn execute(&self, call: &ToolCallInput) -> ToolOutcome;

    /// 收割 runner 内积压的桥接审批记录（`run_code` 子调用的审批条目）。
    /// 普通 runner 不桥接子调用，默认没有记录。
    fn take_approval_records(&self) -> Vec<ApprovalLogRecord> {
        Vec::new()
    }

    /// 同一调用换个沙箱档重跑：`bypass = true` 表示「出沙箱」（`runToolWithSandboxEscape`
    /// 的批准重试）。缺省实现忽略档位、直接 [`ToolRunner::execute`]——只有真能套沙箱的
    /// 执行器（`run_command`）需要覆盖。
    fn execute_sandbox_override(&self, call: &ToolCallInput, _bypass: bool) -> ToolOutcome {
        self.execute(call)
    }

    /// 回合是否已被中止（中止后不再执行剩余写操作）。
    fn should_abort(&self) -> bool {
        false
    }
}

/// 无副作用、可安全并发的只读工具（`agent-loop.ts` 的回退集合）。
pub const READ_ONLY_PARALLEL_TOOLS: [&str; 10] = [
    "list_dir",
    "read_file",
    "read_many",
    "glob",
    "grep",
    "diagnostics",
    "memory_read",
    "session_search",
    "web_search",
    "web_fetch",
];

/// 一批调用的执行结果：`(call, outcome)` 顺序 = 模型给出的顺序（`Promise.all` 语义）。
pub type ToolBatchOutcome = Vec<(ToolCallInput, ToolOutcome)>;

/// 回合中止后为剩余调用补的配对结果（`agent-loop.ts` 的 `abortedMessage`，逐字节一致）。
pub const ABORTED_OUTPUT: &str = "Tool call not executed: the turn was aborted.";

/// 中止占位结果：`ok = false`。
pub fn aborted_outcome() -> ToolOutcome {
    ToolOutcome::text(ABORTED_OUTPUT, false)
}

/// 执行一批工具调用。
///
/// 分派规则照 `agent-loop.ts`：整批 `parallelSafe` 才并发（`Promise.all`），
/// 其余按输入顺序串行；`task` 固定算写类（v1 不做子 Agent 编排）。
/// 中止后剩余调用不再执行，但仍为每条补一个配对的失败结果。
pub fn run_batch(runner: &dyn ToolRunner, calls: &[ToolCallInput]) -> ToolBatchOutcome {
    if calls.len() > 1 && calls.iter().all(|call| is_parallel_safe(runner, call)) {
        run_parallel(runner, calls)
    } else {
        run_serial(runner, calls)
    }
}

/// `parallelSafe(call)`：`task` 先于其它工具启动、结果最后回填（`agent-loop.ts` 的
/// `taskCalls` 分支）；这一层不编排子 Agent，所以即便宿主把它声明成并发安全也按写类串行。
fn is_parallel_safe(runner: &dyn ToolRunner, call: &ToolCallInput) -> bool {
    call.name != "task" && runner.is_parallel_safe(&call.name)
}

fn run_serial(runner: &dyn ToolRunner, calls: &[ToolCallInput]) -> ToolBatchOutcome {
    calls
        .iter()
        .map(|call| {
            // 与 Node 一致：只有串行路径逐条看中止信号——线程放出去就没有「剩余」可言了。
            let outcome = if runner.should_abort() {
                aborted_outcome()
            } else {
                execute_catching_panic(runner, call)
            };
            (call.clone(), outcome)
        })
        .collect()
}

fn run_parallel(runner: &dyn ToolRunner, calls: &[ToolCallInput]) -> ToolBatchOutcome {
    // 进来就已被中止：整批都是「剩余调用」，一条都不执行。
    if runner.should_abort() {
        return calls
            .iter()
            .cloned()
            .map(|call| (call, aborted_outcome()))
            .collect();
    }
    let outcomes: Vec<ToolOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = calls
            .iter()
            .map(|call| scope.spawn(move || execute_catching_panic(runner, call)))
            .collect();
        // 按调用顺序 join → 结果按输入顺序回填（`Promise.all` 语义），与完成顺序无关。
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(outcome) => outcome,
                // `execute` 内部已 catch_unwind，走到这里只可能是结果构造本身炸了；
                // 依旧只让该条失败，不拖垮整批。
                Err(payload) => ToolOutcome::text(panic_output(payload.as_ref()), false),
            })
            .collect()
    });
    calls.iter().cloned().zip(outcomes).collect()
}

/// 单个工具 panic 不能拖垮整批：捕获后该条 `ok = false`，`output` 为 panic 文案
/// （字符串载荷原样取，其它载荷用兜底文案）。
pub(crate) fn execute_catching_panic(runner: &dyn ToolRunner, call: &ToolCallInput) -> ToolOutcome {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner.execute(call))) {
        Ok(outcome) => outcome,
        Err(payload) => ToolOutcome::text(panic_output(payload.as_ref()), false),
    }
}

/// 沙箱逃逸重跑同样要接住 panic：工具内部出错不能把整条会话线程带走。
pub(crate) fn execute_sandbox_override_catching_panic(
    runner: &dyn ToolRunner,
    call: &ToolCallInput,
    bypass: bool,
) -> ToolOutcome {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runner.execute_sandbox_override(call, bypass)
    })) {
        Ok(outcome) => outcome,
        Err(payload) => ToolOutcome::text(panic_output(payload.as_ref()), false),
    }
}

fn panic_output(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "tool panicked".to_owned())
}

/// 只读工具的执行器：把 [`ToolRunner`] 接到 `meow-tool-read` 上。
///
/// 读状态表只是一张提示表，多个并发线程同时 `read_file` 时用 Mutex 串行化临界区；
/// 中毒的锁照样可用（表里的旧值不会造成硬拦截）。
///
/// 表是**进程级共享**的（`meow_tool_read::read_state::shared()`）：`meow-tool-write` 的
/// `edit_file` 查的是同一张，`read_file` 登记过的版本它才看得见。
///
/// ```
/// use meow_core::tools::{ReadOnlyRunner, ToolCallInput, ToolRunner};
///
/// let runner = ReadOnlyRunner::new(std::env::temp_dir());
/// let call = ToolCallInput {
///     id: "call-1".to_owned(),
///     name: "list_dir".to_owned(),
///     arguments: "{\"path\":\".\"}".to_owned(),
/// };
/// let outcome = runner.execute(&call);
/// assert!(outcome.ok);
/// ```
pub struct ReadOnlyRunner {
    pub workspace: PathBuf,
    pub allow_outside_workspace: bool,
    pub state: &'static Mutex<ReadState>,
    pub vision: bool,
}

impl ReadOnlyRunner {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            allow_outside_workspace: false,
            state: meow_tool_read::read_state::shared(),
            vision: false,
        }
    }
}

impl ToolRunner for ReadOnlyRunner {
    fn execute(&self, call: &ToolCallInput) -> ToolOutcome {
        // 畸形参数按空对象处理（各工具再走自己的默认值 / `String(undefined)` 路径）。
        let input: Value = serde_json::from_str(&call.arguments)
            .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let options = meow_tool_read::ToolRunOptions {
            allow_outside_workspace: self.allow_outside_workspace,
            vision: self.vision,
            ..Default::default()
        };
        let result =
            meow_tool_read::execute_tool(&call.name, &input, &self.workspace, &options, &mut state);
        outcome_of(result)
    }
}

/// `ToolResult`（`meow-tool-read` 的契约形状）→ [`ToolOutcome`]。
fn outcome_of(result: ToolResult) -> ToolOutcome {
    let attached = |key: &str| {
        result
            .as_map()
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    ToolOutcome {
        ok: result.ok(),
        output: result.output().to_owned(),
        images: attached("images"),
        documents: attached("documents"),
        videos: attached("videos"),
        sandbox_denial: None,
    }
}

#[cfg(test)]
mod panic_tests {
    use super::*;

    struct PanicRunner;

    impl ToolRunner for PanicRunner {
        fn execute(&self, _call: &ToolCallInput) -> ToolOutcome {
            panic!("boom")
        }
    }

    #[test]
    fn tool_panics_become_failed_tool_outcomes() {
        let call = ToolCallInput {
            id: "call_1".to_owned(),
            name: "write_file".to_owned(),
            arguments: "{}".to_owned(),
        };
        for outcome in [
            execute_catching_panic(&PanicRunner, &call),
            execute_sandbox_override_catching_panic(&PanicRunner, &call, true),
        ] {
            assert!(!outcome.ok);
            assert!(outcome.output.contains("boom"), "{}", outcome.output);
        }
    }
}
