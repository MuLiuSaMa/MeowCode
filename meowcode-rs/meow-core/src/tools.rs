//! 工具分发与批调度（对齐 `src/agent/agent-loop.ts` 的批次分派 + `tool-contract.ts` 的并发判定）。
//!
//! 规则（与 Node 逐条对齐）：
//! - 一批里**全部**是只读工具 → `Promise.all` 语义并发执行，结果按调用顺序回填；
//! - 否则按顺序串行，写操作之间不重叠；
//! - `task`（子 Agent）先于其它工具启动，但结果最后回填——这一层只做占位，子 Agent 编排由宿主实现；
//! - 回合被中止后，剩余调用不再执行，但必须补一条配对的 tool 结果（`Tool call not executed: the turn was aborted.`）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use meow_tool_read::{ReadCoverage, ReadState, ToolResult};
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
    /// `appendApprovalRequested`：`{ turnId, callId, tool, input, diff?, risk? }`。
    Requested {
        call_id: String,
        tool: String,
        input: Value,
        diff: Option<String>,
        risk: Option<meow_approval::CommandRisk>,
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
/// 子回合调用工具时的会话归属（用于 `run_code` / 动态工具的桥接审批挂回父会话）。
#[derive(Debug, Clone, Default)]
pub struct ChildToolScope {
    /// 子 Agent 的会话 id（`agentId`）。
    pub session_id: String,
    pub meta: meow_events::AgentEventMeta,
    pub deny_host_writes: bool,
    pub cancel: Option<meow_providers::net::CancelToken>,
}

pub trait ToolRunner: Sync {
    /// 该工具是否可以进并发批（`isParallelSafe`，覆盖内置与动态工具）。
    fn is_parallel_safe(&self, name: &str) -> bool {
        READ_ONLY_PARALLEL_TOOLS.contains(&name)
    }

    fn execute(&self, call: &ToolCallInput) -> ToolOutcome;

    /// 子 Agent 执行入口：默认同 [`ToolRunner::execute`]；宿主 runner 用它在子回合里
    /// 去掉只属于根 runtime 的白名单（架构图 `rootAgentTools` / 根档位），由子角色的
    /// `AllowedToolsRunner` 负责白名单。`deny_host_writes` 对应验证角色的
    /// `denyHostWrites`（禁 `run_code` 的宿主写桥）。
    fn execute_child(&self, call: &ToolCallInput, _deny_host_writes: bool) -> ToolOutcome {
        self.execute(call)
    }

    /// 带子会话来源作用的子执行入口：默认同 [`ToolRunner::execute_child`]；宿主 runner
    /// 用它给桥接审批补上 `agentId` / `parentSessionId` 与子中止信号。
    fn execute_child_with_scope(
        &self,
        call: &ToolCallInput,
        scope: &crate::tools::ChildToolScope,
    ) -> ToolOutcome {
        self.execute_child(call, scope.deny_host_writes)
    }

    /// 回合层审批门禁已放行这次调用：执行器不必再为同一调用重复弹审批（动态工具）。
    fn mark_approved(&self, _call_id: &str) {}

    /// 子 Agent 的沙箱降级重跑（同上，不带根 runtime 白名单）。
    fn execute_sandbox_override_child(
        &self,
        call: &ToolCallInput,
        bypass: bool,
        _deny_host_writes: bool,
    ) -> ToolOutcome {
        self.execute_sandbox_override(call, bypass)
    }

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
    /// 用户显式附加的文件 / 文件夹（本回合只读工具可直接打开，工作区外也放行）。
    pub extra_read_roots: Vec<String>,
    /// 已读区间覆盖表（read_many 去重）：`None` = 不启用。
    pub coverage: Option<Arc<Mutex<ReadCoverageTracker>>>,
}

impl ReadOnlyRunner {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            allow_outside_workspace: false,
            state: meow_tool_read::read_state::shared(),
            vision: false,
            extra_read_roots: Vec::new(),
            coverage: None,
        }
    }

    /// 启用已读区间覆盖追踪（与 Node `loopGuard.fullyCovered` 同口径）。
    pub fn with_read_coverage(mut self) -> Self {
        self.coverage = Some(Arc::new(Mutex::new(ReadCoverageTracker::default())));
        self
    }
}

/// 已读区间追踪：按文件记录版本、总行数与已读区间，文件变化即作废。
#[derive(Debug, Default)]
pub struct ReadCoverageTracker {
    files: HashMap<String, CoverageFile>,
}

#[derive(Debug)]
struct CoverageFile {
    version: String,
    total: f64,
    ranges: Vec<(f64, f64)>,
}

impl ReadCoverageTracker {
    fn key(file: &Path) -> String {
        let text = file.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    }

    /// 登记一段已读区间（1-based，含端点）。
    pub fn record(&mut self, file: &Path, version: String, total: f64, start: f64, end: f64) {
        if !start.is_finite() || !end.is_finite() || end < start || total <= 0.0 {
            return;
        }
        let key = Self::key(file);
        let same_version = self
            .files
            .get(&key)
            .is_some_and(|entry| entry.version == version);
        let mut ranges = if same_version {
            self.files
                .remove(&key)
                .map(|entry| entry.ranges)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        ranges.push((start, end));
        ranges.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut merged: Vec<(f64, f64)> = Vec::new();
        for (range_start, range_end) in ranges {
            if let Some(last) = merged.last_mut()
                && range_start <= last.1 + 1.0
            {
                if range_end > last.1 {
                    last.1 = range_end;
                }
                continue;
            }
            merged.push((range_start, range_end));
        }
        if merged.len() > 8 {
            let drop = merged.len() - 8;
            merged.drain(..drop);
        }
        if self.files.len() >= 64
            && !self.files.contains_key(&key)
            && let Some(oldest) = self.files.keys().next().cloned()
        {
            self.files.remove(&oldest);
        }
        self.files.insert(
            key,
            CoverageFile {
                version,
                total,
                ranges: merged,
            },
        );
    }

    /// 该文件当前版本是否已被完整读过。
    pub fn is_fully_covered(&self, file: &Path, current_version: &str) -> bool {
        let Some(entry) = self.files.get(&Self::key(file)) else {
            return false;
        };
        if entry.version != current_version || entry.version == "absent" {
            return false;
        }
        entry
            .ranges
            .iter()
            .any(|(start, end)| *start <= 1.0 && *end >= entry.total)
    }
}

fn record_read_coverage(
    tracker: Option<&Arc<Mutex<ReadCoverageTracker>>>,
    workspace: &Path,
    allow_outside_workspace: bool,
    extra_read_roots: &[String],
    tool: &str,
    result: &ToolResult,
) {
    let Some(tracker) = tracker else {
        return;
    };
    if !result.ok() || tool != "read_many" {
        return;
    }
    let Some(entries) = result.as_map().get("readRanges").and_then(Value::as_array) else {
        return;
    };
    let mut guard = tracker.lock().unwrap_or_else(|p| p.into_inner());
    for entry in entries {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let number = |key: &str| entry.get(key).and_then(Value::as_f64).unwrap_or(f64::NAN);
        let Ok(file) = meow_tool_read::resolve_tool_path(
            workspace,
            path,
            allow_outside_workspace,
            extra_read_roots,
        ) else {
            continue;
        };
        let version = meow_tool_read::read_state::file_version(&file);
        guard.record(
            &file,
            version,
            number("total"),
            number("start"),
            number("end"),
        );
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
        let coverage_closure = self.coverage.as_ref().map(|tracker| {
            let tracker = tracker.clone();
            let workspace = self.workspace.clone();
            let extra = self.extra_read_roots.clone();
            let allow = self.allow_outside_workspace;
            move |target: &str| -> bool {
                let Ok(file) = meow_tool_read::resolve_tool_path(&workspace, target, allow, &extra)
                else {
                    return false;
                };
                let version = meow_tool_read::read_state::file_version(&file);
                tracker
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_fully_covered(&file, &version)
            }
        });
        let coverage_ref: Option<&dyn ReadCoverage> = coverage_closure
            .as_ref()
            .map(|closure| closure as &dyn ReadCoverage);
        let options = meow_tool_read::ToolRunOptions {
            allow_outside_workspace: self.allow_outside_workspace,
            extra_read_roots: &self.extra_read_roots,
            vision: self.vision,
            read_coverage: coverage_ref,
            ..Default::default()
        };
        let result =
            meow_tool_read::execute_tool(&call.name, &input, &self.workspace, &options, &mut state);
        if self.coverage.is_some()
            && call.name == "read_file"
            && result.ok()
            && let Some(range) = result.as_map().get("readRange")
            && let Some(path) = input.get("path").and_then(Value::as_str)
            && let Ok(file) = meow_tool_read::resolve_tool_path(
                &self.workspace,
                path,
                self.allow_outside_workspace,
                &self.extra_read_roots,
            )
        {
            let version = meow_tool_read::read_state::file_version(&file);
            let number = |key: &str| range.get(key).and_then(Value::as_f64).unwrap_or(f64::NAN);
            self.coverage
                .as_ref()
                .expect("coverage was just checked")
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record(
                    &file,
                    version,
                    number("total"),
                    number("start"),
                    number("end"),
                );
        }
        record_read_coverage(
            self.coverage.as_ref(),
            &self.workspace,
            self.allow_outside_workspace,
            &self.extra_read_roots,
            &call.name,
            &result,
        );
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
    fn read_many_reuses_a_fully_read_file_until_it_changes() {
        let dir = std::env::temp_dir().join(format!("meow-core-coverage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        let runner = ReadOnlyRunner::new(&dir).with_read_coverage();
        let first = runner.execute(&ToolCallInput {
            id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"a.txt"}"#.to_owned(),
        });
        assert!(first.ok, "{}", first.output);
        let second = runner.execute(&ToolCallInput {
            id: "c2".to_owned(),
            name: "read_many".to_owned(),
            arguments: r#"{"paths":["a.txt"]}"#.to_owned(),
        });
        assert!(second.ok, "{}", second.output);
        assert!(
            second
                .output
                .contains("already read in full earlier this session"),
            "{}",
            second.output
        );
        // 文件变了，旧覆盖区间作废
        std::fs::write(dir.join("a.txt"), "three\nfour\nfive\n").unwrap();
        let third = runner.execute(&ToolCallInput {
            id: "c3".to_owned(),
            name: "read_many".to_owned(),
            arguments: r#"{"paths":["a.txt"]}"#.to_owned(),
        });
        assert!(third.output.contains("three"), "{}", third.output);
        std::fs::remove_dir_all(&dir).ok();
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
