//! `task` 工具：把活派给子 Agent（对齐 `src/agent/runtime.ts` 的 `runSubagentTask`）。
//!
//! 这里是**派发的确定性部分**：入参门禁、并发准入、prompt 派生、回执文案、事件 payload。
//! 真正的子 Agent 运行时（独立会话、独立 agentId、模型循环、审批、落盘）不在本模块里，
//! 由宿主实现并通过 [`prepare_task`] 返回的 [`TaskDispatch`] 接过去。
//!
//! # 接入点（下一轮）
//!
//! `turn.rs` 目前把每次工具调用交给 `runner.execute(call)`（`run_turn` 的串行工具执行分支，
//! 当前在 `meow-core/src/turn.rs:441`）。`task` 是写类工具（`MUTATING_WORKSPACE`），不会进
//! `run_turn` 的只读提前批（当前 `turn.rs:248`），所以只需要改一处：在 `runner.execute(call)`
//! 之前判断 `call.name == "task"`，走：
//!
//! 1. [`validate_task_input`] 校验 `call.arguments`；失败时把
//!    [`format_invalid_arguments_rejection`] 的结果当作 `tool_output`，`ok = false`；
//! 2. [`prepare_task`] 得到 [`TaskPreparation`]：
//!    - [`TaskPreparation::Receipt`]：直接回给模型（预算/并发/角色/嵌套拒绝）；
//!    - [`TaskPreparation::Query`]：wait / list / interrupt / stop 先交给宿主的子 Agent
//!      管理器；活跃表里没有这个 id 时的回执本模块已经给出（[`wait_receipt`] /
//!      [`interrupt_receipt`] / [`stop_receipt`]，list 在 `turn.rs`）；
//!    - [`TaskPreparation::Dispatch`]：宿主生成 `agentId` 与 `startedAt`（`TurnHost::next_uuid`
//!      / `TurnHost::now_iso`），发 `subagent_started`，然后启动子 Agent。
//! 3. 前台：等子 Agent 结束后按状态选 [`completed_receipt`] / [`aborted_receipt`] /
//!    [`failed_run_receipt`]，再用 [`finish_receipt`] 追加 [`starts_left_note`]；
//!    后台：立刻用 [`background_receipt`] 回执，完成时用 [`background_completion_note`]
//!    落 context note。
//! 4. 启动失败：调用 [`restore_start_failure`] 归还预算与名额，再回
//!    [`start_failed_receipt`]。Dispatch 之后、进入 live 表之前，宿主必须把
//!    `TaskState::starting` 加一（Node 的 `startingSubagents`），启动成功或失败后归零，
//!    否则并行的第二次派发会重复占用同一个名额。
//!
//! # TurnHost 需要补的能力
//!
//! 现有 `TurnHost` 已有 `emit` / `now_iso` / `next_uuid` / `aborted`，够本模块用。还缺：
//!
//! - `fn task_state(&self) -> task::TaskState`：当前档位的 `profile_name`、
//!   `max_foreground`（`effectiveSubagentLimit`）、前台/后台活着的数量、`starting`、
//!   本回合已启动数、剩余预算、`enableTaskTool`、允许的角色表；
//! - `fn spawn_subagent(&mut self, plan: &task::TaskDispatch) -> Result<SubagentRun, String>`：
//!   创建独立会话并跑子 Agent。前台要把结果带回来（status/report/error/usage），
//!   后台返回一个句柄，由宿主的完成回调发 `subagent_completed` 并写 context note。
//!   `SubagentRun` 的形状就是 [`completed_receipt`] 需要的 `status` / `report` / `error`
//!   （可带 `usage`）。
//!
//! 事件用 `meow-events` 已有的 `subagent_started` / `subagent_completed` 变体构造
//! （[`subagent_started_event`] / [`subagent_completed_event`]），`TurnHost::emit` 直接发。
//!
//! 契约在 `fixtures/task/`（`node scripts/rust-task-contract.mjs record`）。

use meow_events::{
    AgentRole, EventPayload, JsNumber, MeowEvent, SubagentCompleted, SubagentResumed,
    SubagentStarted, SubagentStatus, UsageSummary,
};
use meow_session::SubagentSummary;
use meow_session::json::{JsObject, JsString, JsValue};
use serde::Serialize;
use serde_json::Value;

/// 每回合默认最多派发几个前台子 Agent（standard 档；真源 `agent-profiles.ts`）。
pub const MAX_SUBAGENTS_PER_TURN: u32 = 3;
/// 后台子 Agent 的独立并发上限（跨回合存活，不占前台名额）。
pub const MAX_BACKGROUND_SUBAGENTS: u32 = 4;
/// 根 Agent 每回合的启动总预算（含嵌套），与并发上限分开。
pub const SUBAGENT_BUDGET_PER_TURN: u32 = 8;
/// `mode="wait"` 的默认/最小/最大超时。
pub const SUBAGENT_WAIT_DEFAULT_MS: u64 = 60_000;
pub const SUBAGENT_WAIT_MIN_MS: u64 = 1_000;
pub const SUBAGENT_WAIT_MAX_MS: u64 = 300_000;

/// `description` 截断长度（JS `slice(0, 100)`，按 UTF-16 码元）。
const DESCRIPTION_MAX_UNITS: usize = 100;
/// `lane_id` 截断长度。
const LANE_ID_MAX_UNITS: usize = 64;
/// 报告回执的截断长度。
const REPORT_MAX_UNITS: usize = 4_000;
/// 拒绝文案里原始参数的截断长度。
const RAW_ARGUMENT_LIMIT: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskMode {
    Spawn,
    Resume,
    Fork,
    Wait,
    List,
    Interrupt,
    Stop,
}

impl TaskMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Resume => "resume",
            Self::Fork => "fork",
            Self::Wait => "wait",
            Self::List => "list",
            Self::Interrupt => "interrupt",
            Self::Stop => "stop",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "spawn" => Self::Spawn,
            "resume" => Self::Resume,
            "fork" => Self::Fork,
            "wait" => Self::Wait,
            "list" => Self::List,
            "interrupt" => Self::Interrupt,
            "stop" => Self::Stop,
            _ => return None,
        })
    }
}

/// 门禁通过后的 `task` 入参。字段保持模型原始字符串，派生（trim/截断）在派发时做。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskArgs {
    pub mode: TaskMode,
    pub description: String,
    pub prompt: Option<String>,
    pub agent_id: Option<String>,
    pub timeout_ms: Option<f64>,
    pub agent_type: Option<String>,
    pub lane_id: Option<String>,
    pub background: bool,
    pub provider: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskInputError {
    /// JSON 本身坏了。措辞来自 serde_json，不逐字节对齐 V8。
    Json(String),
    NotObject,
    InvalidMode,
    Missing {
        field: &'static str,
        required: &'static [&'static str],
    },
    Empty {
        field: &'static str,
    },
}

impl TaskInputError {
    /// 模型可见的原因，逐字节对齐 `validateToolInput`。
    pub fn reason(&self) -> String {
        match self {
            Self::Json(detail) => format!("tool arguments are not valid JSON ({detail})."),
            Self::NotObject => "tool arguments must be a JSON object.".to_owned(),
            Self::InvalidMode => {
                "argument \"mode\" must be one of: spawn, resume, fork, wait, list, interrupt, stop."
                    .to_owned()
            }
            Self::Missing { field, required } => format!(
                "missing required string argument \"{field}\" (required: {}).",
                required.join(", ")
            ),
            Self::Empty { field } => format!("argument \"{field}\" must not be empty."),
        }
    }
}

/// `validateToolInput("task", raw)` 的等价实现。
pub fn validate_task_input(raw: &str) -> Result<TaskArgs, TaskInputError> {
    let text = raw.trim();
    let parsed: Value = serde_json::from_str(if text.is_empty() { "{}" } else { text })
        .map_err(|error| TaskInputError::Json(error.to_string()))?;
    let Value::Object(args) = parsed else {
        return Err(TaskInputError::NotObject);
    };

    let mode = match args.get("mode") {
        None | Some(Value::Null) => TaskMode::Spawn,
        Some(Value::String(value)) => TaskMode::parse(value).ok_or(TaskInputError::InvalidMode)?,
        Some(_) => return Err(TaskInputError::InvalidMode),
    };

    let required: &[&str] = match mode {
        TaskMode::Wait | TaskMode::Interrupt | TaskMode::Stop => &["agent_id"],
        TaskMode::Resume => &["description", "agent_id"],
        TaskMode::List => &[],
        TaskMode::Spawn | TaskMode::Fork => &["description"],
    };
    for field in required {
        let Some(Value::String(value)) = args.get(*field) else {
            return Err(TaskInputError::Missing { field, required });
        };
        if value.trim().is_empty() {
            return Err(TaskInputError::Empty { field });
        }
    }

    let string = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
    Ok(TaskArgs {
        mode,
        description: string("description").unwrap_or_default(),
        prompt: string("prompt"),
        agent_id: string("agent_id"),
        timeout_ms: args.get("timeout_ms").and_then(Value::as_f64),
        agent_type: string("agent_type"),
        lane_id: string("lane_id"),
        background: args.get("background") == Some(&Value::Bool(true)),
        provider: string("provider"),
        reasoning_effort: string("reasoning_effort"),
    })
}

/// `formatToolRejection({ tool: "task", kind: "invalid_arguments" })` 的等价文案。
pub fn format_invalid_arguments_rejection(reason: &str, raw_arguments: &str) -> String {
    let mut lines = vec![
        "Tool call rejected (invalid_arguments).".to_owned(),
        "Tool: task".to_owned(),
        format!("Reason: {reason}"),
    ];
    if !raw_arguments.trim().is_empty() {
        lines.push(format!(
            "Arguments received: {}",
            clip_raw_arguments(raw_arguments)
        ));
    }
    lines.push(
        "Fix: send one JSON object with double-quoted keys, no trailing commas, and every required field present; then call task again."
            .to_owned(),
    );
    lines.join("\n")
}

/// 并发占用提示：这是「同时运行」上限，空出的名额本回合可以继续用。
pub fn starts_left_note(state: &TaskState) -> String {
    format!(
        "Foreground subagents running: {}/{} ({} started this turn). This is a concurrency cap only — start more as slots free up.",
        state.live_foreground, state.max_foreground, state.started_this_turn
    )
}

/// 宿主交给 [`prepare_task`] 的当前派发状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskState {
    /// `activeProfile.name`（错误文案里用它，如「标准 Agent」）。
    pub profile_name: String,
    /// `effectiveSubagentLimit()`：档位默认值或设置覆盖。
    pub max_foreground: u32,
    pub live_foreground: u32,
    pub live_background: u32,
    /// 正在创建、尚未进入 live 表的子 Agent。
    pub starting: u32,
    pub started_this_turn: u32,
    pub budget: u32,
    /// 嵌套深度/角色白名单允许挂 `task`。
    pub task_tool_enabled: bool,
    /// 当前档位允许的 `agent_type`（顺序即错误文案里的顺序）。
    pub allowed_roles: Vec<String>,
}

/// 派发上下文里与父会话有关的派生输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskContext {
    /// 最后一条非空用户消息；用于自动派生 prompt。
    pub parent_goal: Option<String>,
    /// 当前计划；空计划不拼进 prompt。
    pub plan: Vec<PlanStep>,
    /// 宿主生成的子 Agent id。
    pub agent_id: String,
    /// 宿主生成的 ISO 时间戳。
    pub started_at: String,
}

/// 已经通过准入、等宿主启动的子 Agent。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDispatch {
    pub mode: TaskMode,
    pub agent_id: String,
    pub description: String,
    pub prompt: String,
    /// spawn / fork 的生效角色；resume 沿用原子 Agent 的角色，为 `None`。
    pub agent_type: Option<String>,
    pub background: bool,
    pub lane_id: Option<String>,
    pub provider: Option<String>,
    pub reasoning_effort: Option<String>,
    pub started_at: String,
}

/// 要读宿主运行态的模式（wait / list / interrupt / stop），本模块不做结算。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskQuery {
    pub mode: TaskMode,
    pub agent_id: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TaskPreparation {
    Dispatch(TaskDispatch),
    Query(TaskQuery),
    Receipt(TaskResult),
}

/// 一次 `task` 调用的模型可见结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskResult {
    pub output: String,
    pub ok: bool,
    pub status: SubagentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageSummary>,
}

impl TaskResult {
    pub fn with_usage(mut self, usage: UsageSummary) -> Self {
        self.usage = Some(usage);
        self
    }

    /// `JSON.stringify(result)`。
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("TaskResult 序列化不应失败")
    }

    fn failed(output: String, error: Option<String>) -> Self {
        Self {
            output,
            ok: false,
            status: SubagentStatus::Failed,
            error,
            usage: None,
        }
    }
}

/// 派发前的完整准入判定；成功时已经把本回合计数扣掉了。
pub fn prepare_task(
    state: &mut TaskState,
    args: TaskArgs,
    context: &TaskContext,
) -> TaskPreparation {
    match args.mode {
        TaskMode::Wait => {
            return TaskPreparation::Query(TaskQuery {
                mode: args.mode,
                agent_id: args.agent_id,
                timeout_ms: Some(clamp_subagent_wait_ms(args.timeout_ms)),
            });
        }
        TaskMode::List | TaskMode::Interrupt | TaskMode::Stop => {
            return TaskPreparation::Query(TaskQuery {
                mode: args.mode,
                agent_id: args.agent_id,
                timeout_ms: None,
            });
        }
        TaskMode::Resume => return prepare_resume(state, args, context),
        TaskMode::Spawn | TaskMode::Fork => {}
    }

    if !state.task_tool_enabled {
        return TaskPreparation::Receipt(nesting_depth_receipt(&state.profile_name));
    }
    let description = truncate_description(&args.description);
    if description.is_empty() {
        return TaskPreparation::Receipt(missing_description_receipt());
    }
    if state.budget == 0 {
        return TaskPreparation::Receipt(budget_exhausted_receipt());
    }

    let mut agent_type = "general".to_owned();
    if let Some(requested) = args.agent_type.as_deref() {
        if !state.allowed_roles.iter().any(|role| role == requested) {
            return TaskPreparation::Receipt(role_rejected_receipt(
                &state.profile_name,
                requested,
                &state.allowed_roles,
            ));
        }
        if is_builtin_role(requested) {
            agent_type = requested.to_owned();
        }
    }
    if args.mode == TaskMode::Fork && agent_type != "general" {
        return TaskPreparation::Receipt(fork_role_receipt());
    }
    if args.background {
        if state.live_background + state.starting >= MAX_BACKGROUND_SUBAGENTS {
            return TaskPreparation::Receipt(background_limit_receipt());
        }
    } else if state.live_foreground + state.starting >= state.max_foreground {
        return TaskPreparation::Receipt(concurrency_receipt(
            state.max_foreground,
            &state.profile_name,
        ));
    }

    let prompt = match args.prompt.as_deref().map(str::trim) {
        Some(prompt) if !prompt.is_empty() => prompt.to_owned(),
        _ if args.mode == TaskMode::Fork => description.clone(),
        _ => build_subagent_prompt(&description, context.parent_goal.as_deref(), &context.plan),
    };

    state.started_this_turn += 1;
    state.budget = state.budget.saturating_sub(1);

    TaskPreparation::Dispatch(TaskDispatch {
        mode: args.mode,
        agent_id: context.agent_id.clone(),
        description,
        prompt,
        agent_type: Some(agent_type),
        background: args.background,
        lane_id: args
            .lane_id
            .map(|lane| truncate_utf16(lane.trim(), LANE_ID_MAX_UNITS).to_owned()),
        provider: args.provider.map(|provider| provider.trim().to_owned()),
        reasoning_effort: args.reasoning_effort.map(|effort| effort.trim().to_owned()),
        started_at: context.started_at.clone(),
    })
}

fn prepare_resume(state: &mut TaskState, args: TaskArgs, context: &TaskContext) -> TaskPreparation {
    let Some(agent_id) = args
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return TaskPreparation::Receipt(TaskResult::failed(
            "Tool call rejected: mode \"resume\" requires agent_id (the id of a previous subagent)."
                .to_owned(),
            Some("missing agent_id".to_owned()),
        ));
    };
    let description = truncate_description(&args.description);
    let message = args
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| description.clone());
    if message.is_empty() {
        return TaskPreparation::Receipt(TaskResult::failed(
            "Tool call rejected: mode \"resume\" requires prompt or description.".to_owned(),
            Some("missing resume message".to_owned()),
        ));
    }
    if state.budget == 0 {
        return TaskPreparation::Receipt(budget_exhausted_receipt());
    }
    state.started_this_turn += 1;
    state.budget = state.budget.saturating_sub(1);
    TaskPreparation::Dispatch(TaskDispatch {
        mode: TaskMode::Resume,
        agent_id: agent_id.to_owned(),
        description,
        prompt: message,
        agent_type: None,
        background: false,
        lane_id: None,
        provider: args.provider.map(|provider| provider.trim().to_owned()),
        reasoning_effort: args.reasoning_effort.map(|effort| effort.trim().to_owned()),
        started_at: context.started_at.clone(),
    })
}

/// 启动失败（宿主抛错）时归还本回合准入与总预算。
pub fn restore_start_failure(state: &mut TaskState) {
    state.budget = state.budget.saturating_add(1);
    state.started_this_turn = state.started_this_turn.saturating_sub(1);
}

/// 前台子 Agent 结算后追加并发占用提示。
pub fn finish_receipt(mut result: TaskResult, state: &TaskState) -> TaskResult {
    result.output = format!("{}\n\n{}", result.output, starts_left_note(state));
    result
}

/// 后台派发立刻回给模型的结果。
pub fn background_receipt(dispatch: &TaskDispatch, state: &TaskState) -> TaskResult {
    TaskResult {
        output: format!(
            "Subagent \"{}\" started in background. [agent id: {}] Continue with other work; its completion will be reported separately. When its result is needed, call task mode \"wait\" with this agent_id. {}",
            dispatch.description,
            dispatch.agent_id,
            starts_left_note(state)
        ),
        ok: true,
        status: SubagentStatus::Running,
        error: None,
        usage: None,
    }
}

/// `completedSubagentResult`：报告 + agent id 续聊提示。
pub fn completed_receipt(report: &str, agent_id: &str) -> TaskResult {
    let report = clip_text(report, REPORT_MAX_UNITS);
    let mut parts = Vec::with_capacity(2);
    if report.is_empty() {
        parts.push("Subagent finished without a final report.".to_owned());
    } else {
        parts.push(format!("Subagent report:\n{report}"));
    }
    parts.push(format!(
        "[agent id: {agent_id}] Use this id with task mode \"resume\" to continue this subagent later."
    ));
    TaskResult {
        output: parts.join("\n\n"),
        ok: true,
        status: SubagentStatus::Completed,
        error: None,
        usage: None,
    }
}

pub fn aborted_receipt() -> TaskResult {
    TaskResult {
        output: "Subagent aborted before completing the task.".to_owned(),
        ok: false,
        status: SubagentStatus::Aborted,
        error: None,
        usage: None,
    }
}

pub fn failed_run_receipt(error: Option<&str>, report: &str) -> TaskResult {
    TaskResult::failed(
        format!("Subagent failed: {}", error.unwrap_or(report)),
        error.map(str::to_owned),
    )
}

/// 宿主启动子 Agent 时抛错（会话建不出来、角色装配失败等）。
pub fn start_failed_receipt(message: &str) -> TaskResult {
    TaskResult::failed(
        format!("Subagent failed to start: {message}"),
        Some(message.to_owned()),
    )
}

pub fn budget_exhausted_receipt() -> TaskResult {
    TaskResult::failed(
        format!(
            "Subagent budget for this turn is exhausted ({SUBAGENT_BUDGET_PER_TURN} starts including nested ones). Handle the remaining work yourself, or continue in the next turn."
        ),
        Some("subagent budget exhausted".to_owned()),
    )
}

pub fn nesting_depth_receipt(profile_name: &str) -> TaskResult {
    TaskResult::failed(
        format!(
            "Subagent nesting depth reached for {profile_name}. Finish the remaining work in the current agent."
        ),
        Some("nested subagent rejected".to_owned()),
    )
}

pub fn missing_description_receipt() -> TaskResult {
    TaskResult::failed(
        "Tool call rejected: \"description\" must not be empty.".to_owned(),
        Some("missing task description".to_owned()),
    )
}

pub fn concurrency_receipt(max_foreground: u32, profile_name: &str) -> TaskResult {
    let message = format!(
        "Subagent concurrency limit reached: at most {max_foreground} foreground agents may run at once ({profile_name})."
    );
    TaskResult::failed(
        format!("Subagent failed to start: {message}"),
        Some(message),
    )
}

pub fn background_limit_receipt() -> TaskResult {
    let message = format!(
        "Background subagent limit reached: at most {MAX_BACKGROUND_SUBAGENTS} background agents may run at once. Wait for one to finish, or run this one in the foreground."
    );
    TaskResult::failed(
        format!("Subagent failed to start: {message}"),
        Some(message),
    )
}

fn role_rejected_receipt(profile_name: &str, requested: &str, allowed: &[String]) -> TaskResult {
    let message = format!(
        "{profile_name} cannot dispatch agent_type \"{requested}\". Allowed roles: {}.",
        allowed.join(", ")
    );
    TaskResult::failed(
        format!("Subagent failed to start: {message}"),
        Some(message),
    )
}

pub fn fork_role_receipt() -> TaskResult {
    let message = "mode \"fork\" only supports agent_type \"general\".".to_owned();
    TaskResult::failed(
        format!("Subagent failed to start: {message}"),
        Some(message),
    )
}

/// 后台子 Agent 完成时写进父会话的 context note。
pub fn background_completion_note(
    description: &str,
    status: SubagentStatus,
    report: &str,
    error: Option<&str>,
    agent_id: &str,
) -> String {
    let status = match status {
        SubagentStatus::Running => "running",
        SubagentStatus::Completed => "completed",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Aborted => "aborted",
        SubagentStatus::Interrupted => "interrupted",
    };
    let report = clip_text(report, REPORT_MAX_UNITS);
    if report.is_empty() {
        match error.filter(|error| !error.is_empty()) {
            Some(error) => format!(
                "Background subagent \"{description}\" {status}: {error} [agent id: {agent_id}]"
            ),
            None => {
                format!("Background subagent \"{description}\" {status}. [agent id: {agent_id}]")
            }
        }
    } else {
        format!("Background subagent \"{description}\" {status}:\n{report}\n[agent id: {agent_id}]")
    }
}

/// 自动派生 prompt：父请求 → 计划 → 本次任务。
pub fn build_subagent_prompt(
    description: &str,
    parent_goal: Option<&str>,
    plan: &[PlanStep],
) -> String {
    let mut parts = Vec::new();
    if let Some(goal) = parent_goal.filter(|goal| !goal.is_empty()) {
        parts.push(format!("Current user request:\n{}", clip_text(goal, 1_500)));
    }
    if !plan.is_empty() {
        let rendered = plan
            .iter()
            .enumerate()
            .map(|(index, step)| format!("{}. [{}] {}", index + 1, step.status, step.title))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("Current plan:\n{rendered}"));
    }
    parts.push(format!("Your assigned task:\n{description}"));
    parts.push("Only handle this assigned part; other agents may cover the rest.".to_owned());
    parts.join("\n\n")
}

pub fn clamp_subagent_wait_ms(value: Option<f64>) -> u64 {
    match value {
        Some(value) if value.is_finite() => {
            let floored = value.floor();
            if floored <= SUBAGENT_WAIT_MIN_MS as f64 {
                SUBAGENT_WAIT_MIN_MS
            } else if floored >= SUBAGENT_WAIT_MAX_MS as f64 {
                SUBAGENT_WAIT_MAX_MS
            } else {
                floored as u64
            }
        }
        _ => SUBAGENT_WAIT_DEFAULT_MS,
    }
}

/// `waitForSubagent` 在活跃表里查不到该 id 时的回执（`readSubagentWaitResult`）。
///
/// 前提：活跃表里没有这个 id（还在跑的子 Agent 由宿主自己走 `live.completion` 那条路，
/// 输出是「still starting / still running after Ns」，与这里的终态回执无关）。
/// 剩下的只有「会话里已有 summary」这一条路：
/// - 缺 / 非法 `agent_id` 自己拒绝（`validate_task_input` 只保证非空，格式由 Node 的
///   `/^[0-9a-f-]{36}$/i` 再筛一遍）；
/// - `running` 但活跃表里没有 → 上一次运行被中断、终态没落盘；
/// - 终态沿用会话里记的 error，`report` 由宿主从子会话读（`finalAssistantReport`），空串表示没有报告。
///
/// 与 Node 一样不回带 usage：`summary` 里没有它，宿主读到后再 [`TaskResult::with_usage`]。
pub fn wait_receipt(query: &TaskQuery, summaries: &[SubagentSummary], report: &str) -> TaskResult {
    let agent_id = query.agent_id.as_deref().map(str::trim).unwrap_or_default();
    if !is_valid_agent_id(agent_id) {
        return TaskResult::failed(
            "Tool call rejected: mode \"wait\" requires a valid agent_id.".to_owned(),
            Some("invalid agent_id".to_owned()),
        );
    }
    let Some(summary) = subagent_summary(summaries, agent_id) else {
        return subagent_not_found(agent_id);
    };
    if !summary.background {
        return subagent_not_background(agent_id);
    }
    match summary.status.as_str() {
        "running" => TaskResult {
            output: format!(
                "Background subagent \"{agent_id}\" was interrupted before a terminal result was saved. It will not resume automatically."
            ),
            ok: false,
            status: SubagentStatus::Interrupted,
            error: Some("subagent interrupted".to_owned()),
            usage: None,
        },
        "completed" => completed_receipt(report, agent_id),
        "aborted" => TaskResult {
            output: match non_empty(summary.error.as_deref()) {
                Some(error) => format!("Subagent aborted before completing the task: {error}"),
                None => "Subagent aborted before completing the task.".to_owned(),
            },
            ok: false,
            status: SubagentStatus::Aborted,
            error: non_empty(summary.error.as_deref()).map(str::to_owned),
            usage: None,
        },
        "interrupted" => TaskResult {
            output: "Subagent interrupted before completing the task.".to_owned(),
            ok: false,
            status: SubagentStatus::Interrupted,
            error: non_empty(summary.error.as_deref()).map(str::to_owned),
            usage: None,
        },
        // Node 这里是 `summary.error ?? report ?? "unknown error"`：`??` 不跳过空串，
        // 所以空 error 仍然优先于报告（与上面两处的真值判断不同）。
        _ => TaskResult::failed(
            format!(
                "Subagent failed: {}",
                summary.error.as_deref().unwrap_or(report)
            ),
            non_empty(summary.error.as_deref()).map(str::to_owned),
        ),
    }
}

/// `interruptSubagent` 在活跃表里查不到该 id 时的回执：只剩「缺参数」与「没在跑」两条。
pub fn interrupt_receipt(query: &TaskQuery) -> TaskResult {
    let agent_id = query.agent_id.as_deref().map(str::trim).unwrap_or_default();
    if agent_id.is_empty() {
        return TaskResult::failed(
            "Tool call rejected: mode \"interrupt\" requires agent_id.".to_owned(),
            Some("missing agent_id".to_owned()),
        );
    }
    subagent_not_running(agent_id)
}

/// `stopSubagent` 的结果：回执，外加宿主还必须先落的墓碑。
#[derive(Debug, Clone, PartialEq)]
pub struct StopReceipt {
    pub result: TaskResult,
    /// `Some(agent_id)` 表示回执前必须先写墓碑：抽取会话里这条 summary 的字段，
    /// `status = aborted`、`error = "stopped by task tool"`、`stoppedAt = endedAt = 现在`；
    /// 漏写的话下次 resume / fork 还能把已经停掉的子 Agent 拉起来。
    pub tombstone: Option<String>,
}

/// `stopSubagent` 在活跃表里查不到该 id 时的回执。
pub fn stop_receipt(query: &TaskQuery, summaries: &[SubagentSummary]) -> StopReceipt {
    let agent_id = query.agent_id.as_deref().map(str::trim).unwrap_or_default();
    if agent_id.is_empty() {
        return StopReceipt {
            result: TaskResult::failed(
                "Tool call rejected: mode \"stop\" requires agent_id.".to_owned(),
                Some("missing agent_id".to_owned()),
            ),
            tombstone: None,
        };
    }
    let Some(summary) = subagent_summary(summaries, agent_id) else {
        return StopReceipt {
            result: subagent_not_found(agent_id),
            tombstone: None,
        };
    };
    if summary.stopped_at.is_some() {
        return StopReceipt {
            result: TaskResult {
                output: format!("Subagent \"{agent_id}\" was already stopped."),
                ok: true,
                status: SubagentStatus::Aborted,
                error: None,
                usage: None,
            },
            tombstone: None,
        };
    }
    StopReceipt {
        // description 原样用：Node 的 `??` 不跳过空串，只有字段缺失才回落到 agentId。
        result: TaskResult {
            output: format!(
                "Subagent \"{}\" was stopped. It cannot be resumed; spawn a new subagent instead.",
                summary.description
            ),
            ok: true,
            status: SubagentStatus::Aborted,
            error: None,
            usage: None,
        },
        tombstone: Some(agent_id.to_owned()),
    }
}

fn subagent_summary<'a>(
    summaries: &'a [SubagentSummary],
    agent_id: &str,
) -> Option<&'a SubagentSummary> {
    summaries
        .iter()
        .find(|summary| summary.agent_id == agent_id)
}

fn subagent_not_found(agent_id: &str) -> TaskResult {
    TaskResult::failed(
        format!("Background subagent \"{agent_id}\" was not found in this session."),
        Some("subagent not found".to_owned()),
    )
}

fn subagent_not_background(agent_id: &str) -> TaskResult {
    TaskResult::failed(
        format!(
            "Subagent \"{agent_id}\" was not started in background; only background subagents can be waited on."
        ),
        Some("subagent is not background".to_owned()),
    )
}

fn subagent_not_running(agent_id: &str) -> TaskResult {
    TaskResult::failed(
        format!(
            "Subagent \"{agent_id}\" is not running. Use mode=\"list\" to see available subagents."
        ),
        Some("subagent not running".to_owned()),
    )
}

// ---------------------------------------------------------------------------
// 跨进程恢复：持久化的 `subagent` 索引 + 磁盘上的子会话转录
// ---------------------------------------------------------------------------

/// 持久化 `running` 但进程里没有活跃 runtime：读侧投影成 `interrupted`。
///
/// Node 在 `server.ts:1388`（`/session` 快照）与 `runtime.ts:7120`（`listSubagents`）都这样
/// 投影，且**不重写索引**（`runtime.subagent.test.ts` 的
/// "projects a stale running summary as interrupted without rewriting the index"）。
pub fn recovered_status(status: &str, live: bool) -> &str {
    if status == "running" && !live {
        "interrupted"
    } else {
        status
    }
}

/// `listSubagents` 的 `resumable`：没有墓碑且投影后不是运行中。
pub fn is_resumable(summary: &SubagentSummary, live: bool) -> bool {
    summary.stopped_at.is_none() && recovered_status(&summary.status, live) != "running"
}

/// `listSubagents`（`runtime.ts:7113`）的模型可见回执。
///
/// `live_ids` 是进程里仍在跑的 id（Rust 的生产路径恒为空：前台子 Agent 在本回合内联跑完，
/// 没有可供查询的活跃注册表）；`live_count` 是活跃表大小（`liveSubagents.size`，可能包含
/// 还没进索引的 id）。契约回放会把录制时的假活跃表传进来。
pub fn list_receipt(
    summaries: &[SubagentSummary],
    live_ids: &[String],
    live_count: usize,
) -> TaskResult {
    if summaries.is_empty() && live_count == 0 {
        return TaskResult {
            output: "No subagents in this session.".to_owned(),
            ok: true,
            status: SubagentStatus::Completed,
            error: None,
            usage: None,
        };
    }
    let rows: Vec<String> = summaries
        .iter()
        .map(|summary| {
            let live = live_ids.iter().any(|id| id == &summary.agent_id);
            let status = recovered_status(&summary.status, live);
            let resumable = is_resumable(summary, live);
            let mut row = format!("- {} [{status}] {}", summary.agent_id, summary.description);
            if summary.background {
                row.push_str(" (background)");
            }
            if let Some(agent_type) = summary.agent_type.as_deref() {
                row.push_str(&format!(" · {agent_type}"));
            }
            if let Some(duration_ms) = summary.duration_ms {
                row.push_str(&format!(
                    " · {}s",
                    ((duration_ms / 1000.0).round() as i64).max(1)
                ));
            }
            if summary.stopped_at.is_some() {
                row.push_str(" · stopped");
            } else if resumable {
                row.push_str(" · resumable");
            }
            row
        })
        .collect();
    TaskResult {
        output: format!(
            "Subagents in this session ({} total, {live_count} running):\n{}",
            summaries.len(),
            rows.join("\n")
        ),
        ok: true,
        status: SubagentStatus::Completed,
        error: None,
        usage: None,
    }
}

/// 恢复入口的拒绝理由（`startSubagentResume` + `loadOwnedSubagentStore`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeError {
    StillRunning,
    Stopped,
    InvalidId,
    NotFound,
}

impl ResumeError {
    /// 模型 / 路由可见的原文（`runtime.ts:7351` 起）。
    pub fn message(self) -> &'static str {
        match self {
            Self::StillRunning => "Subagent is still running.",
            Self::Stopped => {
                "Subagent was stopped and cannot be resumed; spawn a new subagent instead."
            }
            Self::InvalidId => "Invalid subagent id.",
            Self::NotFound => "Subagent not found.",
        }
    }
}

impl std::fmt::Display for ResumeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for ResumeError {}

/// 子会话头里恢复路径真正用到的字段（`startSubagentResume` 的 `header.*`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeHeader {
    pub agent_type: String,
    pub description: String,
    pub call_id: String,
}

fn entry_text(entry: &JsValue, key: &str) -> Option<String> {
    entry
        .get(key)
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// 会话里的最后一个 `title`（`session.title`）。
fn last_title(entries: &[JsValue]) -> Option<String> {
    for entry in entries.iter().rev() {
        if entry_text(entry, "type").as_deref() == Some("title") {
            return entry_text(entry, "title");
        }
    }
    None
}

/// `startSubagentResume` 的守卫顺序：活跃 → 墓碑 → id 形状（`loadOwnedSubagentStore`）。
///
/// 转录是否存在不在这里判：Node 先过这两道，再 `loadOwnedSubagentStore` 读文件。
pub fn resume_precheck(
    summaries: &[SubagentSummary],
    live: bool,
    agent_id: &str,
) -> Result<(), ResumeError> {
    if live {
        return Err(ResumeError::StillRunning);
    }
    if summaries
        .iter()
        .find(|summary| summary.agent_id == agent_id)
        .is_some_and(|summary| summary.stopped_at.is_some())
    {
        return Err(ResumeError::Stopped);
    }
    if !is_valid_agent_id(agent_id) {
        return Err(ResumeError::InvalidId);
    }
    Ok(())
}

/// `loadOwnedSubagentStore` 的头部校验：`session` + `agentKind === "subagent"` +
/// `parentSessionId === 当前父会话`（Node 不校验头部 id 与请求 id 相等）。
pub fn resume_header(
    entries: &[JsValue],
    parent_session_id: &str,
) -> Result<ResumeHeader, ResumeError> {
    let Some(header) = entries.first() else {
        return Err(ResumeError::NotFound);
    };
    let valid = entry_text(header, "type").as_deref() == Some("session")
        && entry_text(header, "agentKind").as_deref() == Some("subagent")
        && entry_text(header, "parentSessionId").as_deref() == Some(parent_session_id);
    if !valid {
        return Err(ResumeError::NotFound);
    }
    Ok(ResumeHeader {
        agent_type: entry_text(header, "agentType").unwrap_or_else(|| "general".to_owned()),
        description: entry_text(header, "description")
            .or_else(|| last_title(entries))
            .unwrap_or_else(|| "子 Agent".to_owned()),
        call_id: entry_text(header, "parentCallId").unwrap_or_default(),
    })
}

/// `task mode="resume"` 的失败回执（`Subagent resume failed: {message}`）。
pub fn resume_failed_receipt(message: &str) -> TaskResult {
    TaskResult::failed(
        format!("Subagent resume failed: {message}"),
        Some(message.to_owned()),
    )
}

/// `subagent` 索引最后一条的 `usage`（Node 的 `SubagentSummary.usage`）。
pub fn summary_usage(entries: &[JsValue], agent_id: &str) -> Option<UsageSummary> {
    let mut usage: Option<&JsValue> = None;
    for entry in entries {
        if entry_text(entry, "type").as_deref() != Some("subagent") {
            continue;
        }
        if entry_text(entry, "agentId").as_deref() != Some(agent_id) {
            continue;
        }
        usage = entry.get("usage");
    }
    let value = usage?;
    serde_json::from_str(&value.stringify()?).ok()
}

/// `task wait` 超时但后台子 Agent 仍在跑：模型可以继续别的工作或再等一次。
pub fn still_running_receipt(agent_id: &str, timeout_ms: u64) -> TaskResult {
    TaskResult {
        output: format!(
            "Subagent \"{agent_id}\" is still running after {}s. Continue with other work, or call task mode \"wait\" again.",
            timeout_ms / 1000
        ),
        ok: false,
        status: SubagentStatus::Running,
        error: None,
        usage: None,
    }
}

/// 终态 `wait` 的回执（子会话转录读得到，`readSubagentWaitResult` 的后半段）。
pub fn wait_terminal_receipt(
    summary: &SubagentSummary,
    agent_id: &str,
    report: &str,
    usage: Option<UsageSummary>,
) -> TaskResult {
    let error = non_empty(summary.error.as_deref());
    let mut result = match summary.status.as_str() {
        "completed" => completed_receipt(report, agent_id),
        "aborted" => TaskResult {
            output: match error {
                Some(error) => format!("Subagent aborted before completing the task: {error}"),
                None => "Subagent aborted before completing the task.".to_owned(),
            },
            ok: false,
            status: SubagentStatus::Aborted,
            error: error.map(str::to_owned),
            usage: None,
        },
        "interrupted" => TaskResult {
            output: "Subagent interrupted before completing the task.".to_owned(),
            ok: false,
            status: SubagentStatus::Interrupted,
            error: error.map(str::to_owned),
            usage: None,
        },
        // `summary.error ?? report ?? "unknown error"`：`??` 不跳过空串。
        _ => TaskResult::failed(
            format!(
                "Subagent failed: {}",
                summary.error.as_deref().unwrap_or(report)
            ),
            error.map(str::to_owned),
        ),
    };
    result.usage = usage;
    result
}

/// 终态 `wait` 但子会话转录读不到（`readSubagentWaitResult` 的 catch 分支）。
///
/// `detail` 在 Node 恒为 `"Subagent not found."`（`loadOwnedSubagentStore` 把文件缺失、
/// 头部不合法、id 非法都归一成这一句），保留参数是为了与 Node 的插值逐字节对齐。
pub fn wait_unreadable_receipt(
    summary: &SubagentSummary,
    agent_id: &str,
    detail: &str,
    usage: Option<UsageSummary>,
) -> TaskResult {
    if summary.status == "completed" {
        let mut result = completed_receipt("", agent_id);
        result.ok = false;
        result.output = format!(
            "{}\n\nSaved subagent transcript could not be read: {detail}",
            result.output
        );
        result.error = Some(detail.to_owned());
        result.usage = usage;
        return result;
    }
    TaskResult {
        output: format!(
            "Subagent {}: {}\n\nSaved subagent transcript could not be read: {detail}",
            summary.status,
            summary.error.as_deref().unwrap_or("unknown error")
        ),
        ok: false,
        status: match summary.status.as_str() {
            "aborted" => SubagentStatus::Aborted,
            "interrupted" => SubagentStatus::Interrupted,
            _ => SubagentStatus::Failed,
        },
        error: Some(summary.error.as_deref().unwrap_or(detail).to_owned()),
        usage,
    }
}

/// JS 真值判断里的空串：`summary.error ? … : …` 与 `… ? { error } : …` 都跳过 `""`。
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

/// `/^[0-9a-f-]{36}$/i`（`loadOwnedSubagentStore` 与 `wait` 共用的形状校验）。
pub fn is_valid_agent_id(agent_id: &str) -> bool {
    agent_id.len() == 36
        && agent_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// `subagent_started` 事件（键序 = Node emit 点）。
pub fn subagent_started_event(
    session_id: &str,
    parent_session_id: &str,
    call_id: &str,
    dispatch: &TaskDispatch,
) -> MeowEvent {
    MeowEvent::new(EventPayload::SubagentStarted(SubagentStarted {
        session_id: session_id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        agent_id: dispatch.agent_id.clone(),
        call_id: call_id.to_owned(),
        description: dispatch.description.clone(),
        agent_type: dispatch.agent_type.as_deref().map(agent_role),
        background: Some(dispatch.background),
        prompt: dispatch.prompt.clone(),
        started_at: dispatch.started_at.clone(),
    }))
}

/// `subagent_resumed` 事件（键序 = Node `startSubagentResume` 的 emit 点）。
pub fn subagent_resumed_event(
    session_id: &str,
    call_id: &str,
    dispatch: &TaskDispatch,
    prompt: &str,
) -> MeowEvent {
    MeowEvent::new(EventPayload::SubagentResumed(SubagentResumed {
        session_id: session_id.to_owned(),
        parent_session_id: session_id.to_owned(),
        agent_id: dispatch.agent_id.clone(),
        call_id: call_id.to_owned(),
        description: dispatch.description.clone(),
        agent_type: dispatch.agent_type.as_deref().map(agent_role),
        background: Some(dispatch.background),
        prompt: prompt.to_owned(),
        started_at: dispatch.started_at.clone(),
    }))
}

/// 恢复开始时写进父会话的 `subagent` 运行条目（`appendSubagent` 的键序）。
pub fn resume_running_entry(
    header: &ResumeHeader,
    agent_id: &str,
    background: bool,
    started_at: &str,
) -> JsValue {
    let mut object = JsObject::new();
    object.set("agentId", JsValue::from(agent_id));
    object.set("callId", JsValue::from(header.call_id.as_str()));
    object.set("description", JsValue::from(header.description.as_str()));
    if !header.agent_type.is_empty() {
        object.set("agentType", JsValue::from(header.agent_type.as_str()));
    }
    object.set("background", JsValue::Bool(background));
    object.set("status", JsValue::from("running"));
    object.set("startedAt", JsValue::from(started_at));
    JsValue::Object(object)
}

/// `subagent_completed` 事件（键序 = Node emit 点）。
#[allow(clippy::too_many_arguments)]
pub fn subagent_completed_event(
    session_id: &str,
    call_id: &str,
    dispatch: &TaskDispatch,
    status: SubagentStatus,
    report: &str,
    error: Option<&str>,
    ended_at: &str,
    duration_ms: u64,
    usage: Option<UsageSummary>,
) -> MeowEvent {
    let report = clip_text(report, REPORT_MAX_UNITS);
    MeowEvent::new(EventPayload::SubagentCompleted(SubagentCompleted {
        session_id: session_id.to_owned(),
        parent_session_id: session_id.to_owned(),
        agent_id: dispatch.agent_id.clone(),
        call_id: call_id.to_owned(),
        description: dispatch.description.clone(),
        agent_type: dispatch.agent_type.as_deref().map(agent_role),
        background: Some(dispatch.background),
        status,
        error: error.map(str::to_owned),
        report: (!report.is_empty()).then_some(report),
        ended_at: ended_at.to_owned(),
        duration_ms: JsNumber::from(duration_ms),
        usage,
    }))
}

fn agent_role(name: &str) -> AgentRole {
    serde_json::from_value(Value::String(name.to_owned())).unwrap_or(AgentRole::General)
}

fn is_builtin_role(name: &str) -> bool {
    matches!(
        name,
        "general"
            | "explore"
            | "planner"
            | "scoper"
            | "depth-prober"
            | "implementer"
            | "reviewer"
            | "verifier"
            | "fresh-verifier"
            | "juror"
            | "sweeper"
            | "goal-checker"
            | "custom"
    )
}

fn truncate_description(raw: &str) -> String {
    truncate_utf16(raw.trim(), DESCRIPTION_MAX_UNITS).to_owned()
}

fn clip_text(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if utf16_len(trimmed) > max {
        format!("{}…", truncate_utf16(trimmed, max))
    } else {
        trimmed.to_owned()
    }
}

fn clip_raw_arguments(raw: &str) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if utf16_len(&flat) <= RAW_ARGUMENT_LIMIT {
        flat
    } else {
        format!("{}…", truncate_utf16(&flat, RAW_ARGUMENT_LIMIT))
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JS `slice(0, max)` 的近似：按 UTF-16 码元截断，但不切开代理对。
fn truncate_utf16(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, character) in text.char_indices() {
        let width = character.len_utf16();
        if units + width > max {
            return &text[..index];
        }
        units += width;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "11111111-1111-4111-8111-111111111111";

    fn summary_of(status: &str, background: bool) -> SubagentSummary {
        SubagentSummary {
            agent_id: ID.to_owned(),
            call_id: "call-task".to_owned(),
            description: "审计 runtime".to_owned(),
            status: status.to_owned(),
            started_at: "2026-01-01T00:00:00.000Z".to_owned(),
            agent_type: Some("general".to_owned()),
            background,
            ended_at: Some("2026-01-01T00:00:01.000Z".to_owned()),
            duration_ms: Some(1_000.0),
            error: None,
            stopped_at: None,
        }
    }

    fn query(mode: TaskMode, agent_id: Option<&str>) -> TaskQuery {
        TaskQuery {
            mode,
            agent_id: agent_id.map(str::to_owned),
            timeout_ms: None,
        }
    }

    fn wait(agent_id: Option<&str>, summaries: &[SubagentSummary], report: &str) -> TaskResult {
        wait_receipt(&query(TaskMode::Wait, agent_id), summaries, report)
    }

    fn assert_receipt(
        result: &TaskResult,
        ok: bool,
        status: SubagentStatus,
        output: &str,
        error: Option<&str>,
    ) {
        assert_eq!(result.ok, ok, "ok");
        assert_eq!(result.status, status, "status");
        assert_eq!(result.output, output, "output");
        assert_eq!(result.error.as_deref(), error, "error");
        assert!(result.usage.is_none(), "usage");
    }

    #[test]
    fn wait_rejects_missing_or_malformed_agent_id() {
        for agent_id in [
            None,
            Some(""),
            Some("   "),
            Some("not-a-uuid"),
            Some("11111111-1111-4111-8111-11111111111"),
            Some("11111111-1111-4111-8111-1111111111111"),
            Some("g1111111-1111-4111-8111-111111111111"),
        ] {
            let result = wait(agent_id, &[], "");
            assert_receipt(
                &result,
                false,
                SubagentStatus::Failed,
                "Tool call rejected: mode \"wait\" requires a valid agent_id.",
                Some("invalid agent_id"),
            );
        }
    }

    #[test]
    fn wait_on_agent_outside_the_session_is_not_found() {
        let result = wait(Some(ID), &[], "");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Failed,
            &format!("Background subagent \"{ID}\" was not found in this session."),
            Some("subagent not found"),
        );
    }

    #[test]
    fn wait_on_foreground_subagent_is_rejected() {
        let result = wait(Some(ID), &[summary_of("completed", false)], "done");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Failed,
            &format!(
                "Subagent \"{ID}\" was not started in background; only background subagents can be waited on."
            ),
            Some("subagent is not background"),
        );
    }

    #[test]
    fn wait_on_running_summary_without_live_agent_is_interrupted() {
        let result = wait(Some(ID), &[summary_of("running", true)], "");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Interrupted,
            &format!(
                "Background subagent \"{ID}\" was interrupted before a terminal result was saved. It will not resume automatically."
            ),
            Some("subagent interrupted"),
        );
    }

    #[test]
    fn wait_replays_completed_summary() {
        let result = wait(Some(ID), &[summary_of("completed", true)], "All green.");
        assert_receipt(
            &result,
            true,
            SubagentStatus::Completed,
            &format!(
                "Subagent report:\nAll green.\n\n[agent id: {ID}] Use this id with task mode \"resume\" to continue this subagent later."
            ),
            None,
        );
        let result = wait(Some(ID), &[summary_of("completed", true)], "");
        assert_receipt(
            &result,
            true,
            SubagentStatus::Completed,
            &format!(
                "Subagent finished without a final report.\n\n[agent id: {ID}] Use this id with task mode \"resume\" to continue this subagent later."
            ),
            None,
        );
    }

    #[test]
    fn wait_replays_aborted_summary() {
        let mut with_error = summary_of("aborted", true);
        with_error.error = Some("boom".to_owned());
        let result = wait(Some(ID), &[with_error], "ignored");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Aborted,
            "Subagent aborted before completing the task: boom",
            Some("boom"),
        );

        // Node 这里是真值判断，空串 error 当作没有。
        let mut empty_error = summary_of("aborted", true);
        empty_error.error = Some(String::new());
        let result = wait(Some(ID), &[empty_error], "ignored");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Aborted,
            "Subagent aborted before completing the task.",
            None,
        );
    }

    #[test]
    fn wait_replays_interrupted_summary() {
        let mut summary = summary_of("interrupted", true);
        summary.error = Some("parent turn aborted".to_owned());
        let result = wait(Some(ID), &[summary], "ignored");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Interrupted,
            "Subagent interrupted before completing the task.",
            Some("parent turn aborted"),
        );
    }

    #[test]
    fn wait_replays_failed_summary() {
        let mut with_error = summary_of("failed", true);
        with_error.error = Some("model crashed".to_owned());
        let result = wait(Some(ID), &[with_error], "partial report");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Failed,
            "Subagent failed: model crashed",
            Some("model crashed"),
        );

        // 没有 error 时用报告。
        let result = wait(Some(ID), &[summary_of("failed", true)], "partial report");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Failed,
            "Subagent failed: partial report",
            None,
        );

        // `??` 不跳过空串：空 error 优先于报告，尾巴留空。
        let mut empty_error = summary_of("wild-state", true);
        empty_error.error = Some(String::new());
        let result = wait(Some(ID), &[empty_error], "partial report");
        assert_receipt(
            &result,
            false,
            SubagentStatus::Failed,
            "Subagent failed: ",
            None,
        );
    }

    #[test]
    fn interrupt_without_live_agent() {
        for agent_id in [None, Some(""), Some("   ")] {
            let result = interrupt_receipt(&query(TaskMode::Interrupt, agent_id));
            assert_receipt(
                &result,
                false,
                SubagentStatus::Failed,
                "Tool call rejected: mode \"interrupt\" requires agent_id.",
                Some("missing agent_id"),
            );
        }
        let result = interrupt_receipt(&query(TaskMode::Interrupt, Some(ID)));
        assert_receipt(
            &result,
            false,
            SubagentStatus::Failed,
            &format!(
                "Subagent \"{ID}\" is not running. Use mode=\"list\" to see available subagents."
            ),
            Some("subagent not running"),
        );
    }

    #[test]
    fn stop_rejects_missing_agent_id() {
        for agent_id in [None, Some(""), Some("  ")] {
            let receipt = stop_receipt(&query(TaskMode::Stop, agent_id), &[]);
            assert_receipt(
                &receipt.result,
                false,
                SubagentStatus::Failed,
                "Tool call rejected: mode \"stop\" requires agent_id.",
                Some("missing agent_id"),
            );
            assert_eq!(receipt.tombstone, None);
        }
    }

    #[test]
    fn stop_on_agent_outside_the_session_is_not_found() {
        let receipt = stop_receipt(&query(TaskMode::Stop, Some(ID)), &[]);
        assert_receipt(
            &receipt.result,
            false,
            SubagentStatus::Failed,
            &format!("Background subagent \"{ID}\" was not found in this session."),
            Some("subagent not found"),
        );
        assert_eq!(receipt.tombstone, None);
    }

    #[test]
    fn stop_on_tombstoned_agent_is_a_no_op() {
        let mut summary = summary_of("aborted", true);
        summary.stopped_at = Some("2026-01-01T00:00:02.000Z".to_owned());
        let receipt = stop_receipt(&query(TaskMode::Stop, Some(ID)), &[summary]);
        assert_receipt(
            &receipt.result,
            true,
            SubagentStatus::Aborted,
            &format!("Subagent \"{ID}\" was already stopped."),
            None,
        );
        assert_eq!(receipt.tombstone, None);
    }

    #[test]
    fn stop_asks_for_a_tombstone_before_the_receipt() {
        let receipt = stop_receipt(
            &query(TaskMode::Stop, Some(ID)),
            &[summary_of("running", true)],
        );
        assert_receipt(
            &receipt.result,
            true,
            SubagentStatus::Aborted,
            "Subagent \"审计 runtime\" was stopped. It cannot be resumed; spawn a new subagent instead.",
            None,
        );
        assert_eq!(receipt.tombstone.as_deref(), Some(ID));
    }

    #[test]
    fn stop_prints_an_empty_description_as_is() {
        let mut nameless = summary_of("running", true);
        nameless.description = String::new();
        let receipt = stop_receipt(&query(TaskMode::Stop, Some(ID)), &[nameless]);
        assert_eq!(
            receipt.result.output,
            "Subagent \"\" was stopped. It cannot be resumed; spawn a new subagent instead."
        );
    }

    fn state() -> TaskState {
        TaskState {
            profile_name: "标准 Agent".to_owned(),
            max_foreground: MAX_SUBAGENTS_PER_TURN,
            live_foreground: 0,
            live_background: 0,
            starting: 0,
            started_this_turn: 0,
            budget: SUBAGENT_BUDGET_PER_TURN,
            task_tool_enabled: true,
            allowed_roles: vec!["general".to_owned()],
        }
    }

    fn context() -> TaskContext {
        TaskContext {
            parent_goal: None,
            plan: Vec::new(),
            agent_id: ID.to_owned(),
            started_at: "2026-01-01T00:00:00.000Z".to_owned(),
        }
    }

    fn wait_query(trailing: &str) -> TaskQuery {
        let raw = format!("{{\"mode\":\"wait\",\"agent_id\":\"{ID}\"{trailing}}}");
        let args = validate_task_input(&raw).expect("wait 参数应当过门禁");
        match prepare_task(&mut state(), args, &context()) {
            TaskPreparation::Query(query) => query,
            other => panic!("wait 应当走 Query：{other:?}"),
        }
    }

    #[test]
    fn wait_query_carries_the_clamped_timeout() {
        assert_eq!(wait_query("").timeout_ms, Some(SUBAGENT_WAIT_DEFAULT_MS));
        assert_eq!(
            wait_query(",\"timeout_ms\":200").timeout_ms,
            Some(SUBAGENT_WAIT_MIN_MS)
        );
        assert_eq!(
            wait_query(",\"timeout_ms\":900000").timeout_ms,
            Some(SUBAGENT_WAIT_MAX_MS)
        );
        assert_eq!(wait_query(",\"timeout_ms\":1500.9").timeout_ms, Some(1500));
        assert_eq!(
            wait_query(",\"timeout_ms\":\"soon\"").timeout_ms,
            Some(SUBAGENT_WAIT_DEFAULT_MS)
        );
    }
}
