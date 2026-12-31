//! 回合宿主：把 `meow-core` 的回合循环接到 meow-server 的运行时设施上。
//!
//! 与 Node 端 `src/agent/runtime.ts` 的分工一致——循环只做「请求 → 流 → 工具 → 再请求」，
//! 这里补齐它要求宿主提供的东西：
//!
//! - **事件出口**：`TurnHost::emit` → `MeowEvent::to_json_string()` → [`EventHub::publish`]，
//!   `seq` 由 EventHub 追加（`server.ts` 的 `broadcast`），有 trace 时按 `{ ...event, traceId }`
//!   的展开顺序追加在末尾；`/event` 的 SSE 语义（重放、整流、心跳）由 EventHub 负责。
//! - **工具执行**：[`HostToolRunner`] 按工具名把调用分给 `meow-core` 的
//!   [`ReadOnlyRunner`] / [`WriteRunner`]，`run_command` 走 [`crate::tool_exec`]
//!   （`meow-tool-exec` 的执行面 + `meow-sandbox` 的策略 + 共享中止旗标）；`task`
//!   由 core 的派发接管（宿主用 [`TaskRuntime`] 提供准入参数与角色配置）。批调度
//!   （只读并发、写串行、中止补结果）与 `agent-loop.ts` 一致，因为
//!   `ToolRunner::is_parallel_safe` 沿用 core 的只读集合。
//! - **审批**：门禁、预览 diff、`approval_requested` / `approval` 条目都在 core 里；
//!   宿主只通过 [`ApprovalPolicy`] 给最终决策。非 `ask` 模式不会走到这里。
//! - **会话落盘**：[`HostSession`] 包一条 [`SessionStore`]；每个回合开一个
//!   `SessionLog`，`run_turn` 自己落 checkpoint / turn_start / 消息 / usage / metrics / turn_end。
//! - **时钟 / id**：`TurnClock` 与 `meow_session::IdSource` 都可注入，端到端测试给的是
//!   递增的脚本源；生产默认是系统时间与随机 UUID。
//!
//! # 刻意没接 / 缺少的能力
//!
//! 下面几条都是**接口或基础设施还没给**，按约定不去改别人的文件（`turn.rs` / `events.rs` /
//! `meow-context`），先在这里绕开；括号里是建议的签名。
//!
//! 1. **交互审批是同步的**。`TurnHost::approve(&mut self, …) -> ApprovalDecision` 没有 async
//!    位置，宿主没法等 `/event` 那侧的用户决定。现在 [`ServerTurnHost`] 的默认策略是
//!    [`DenyAll`]（安全侧；`ask` 模式的工具会被拒绝），需要自动放行时注入 [`AutoApprove`]。
//!    建议：`fn approve<'a>(&'a mut self, request: &'a ApprovalRequest)
//!    -> Pin<Box<dyn Future<Output = ApprovalDecision> + Send + 'a>>`。
//! 2. **EventHub 只收 `Value`**。`MeowEvent` 的数字是 `JsNumber`（JS 的 `Number::toString`），
//!    走 `serde_json::from_str::<Value>` 再序列化会把指数写法归一（例如 `1e+21` → `1e21`）；
//!    常规整数 / 小数不受影响。建议：`EventHub::publish_text(&self, payload: &str) -> u64`，
//!    直接把 `to_json_string_with_frame` 的文本送进重放缓冲。
//! 3. **`SessionStore` 不是 `Send`**（`StoreEnv` 里是 `Box<dyn IdSource>`）。单条会话的回合
//!    可以跑在当前线程上，但跨线程 spawn 需要给会话做一个 actor（一条会话一个任务 + 通道），
//!    这也是多会话并发还没接的根因。建议：给 `IdSource` / `StoreEnv` 加 `Send`，或让服务端
//!    为每条会话持有专用线程。
//! 4. **没有真实 provider 的消费入口**。`ServerTurnHost::new` 已用 `ReqwestTransport` 组好
//!    传输，但服务端还没有 `POST /prompt` 之类启动回合的路由（本批次只做宿主与装配）。
//! 5. **`task` 只接上了前台派发**。宿主通过 [`TaskRuntime`] 注入 `TaskConfig` 与各
//!    `agent_type` 的静态输入后，`task` 走 core 的 `run_task_call`（子会话、事件、
//!    回执都在 core 里）；后台任务（`background=true`）、`mode=resume/fork/list/…` 与
//!    并发上限之外的调度仍按 core 的「不支持」回执返回。档位 / 角色注册表属于 runtime 装配，
//!    调用方按 Node 的 `agent-profiles` 填 [`TaskRuntime`]。
//! 6. **工具覆盖不完整**。Rust 侧执行器目前只有 `meow-tool-read` 的 5 个只读工具、
//!    `meow-tool-write` 的 6 个写类工具、`run_command`（见 [`crate::tool_exec`]）与
//!    MCP 动态工具（见 [`crate::mcp_tools`]）；`job`（后台任务管理器）、`browser_*`
//!    仍会回 `Unknown tool`。只读模式的拦截名单仍按 `APPROVAL_TOOLS` 走，覆盖了
//!    `run_command`；MCP 工具按 Node 的口径一律拦（见 [`HostToolRunner`]）。
//! 7. **上下文治理 / 中断恢复**：裁剪、压缩、`classifyCache` 的完整前缀判定在 `meow-context`
//!    与后续批次；中止只有共享旗标（`AbortFlag`），没有「重启后续跑上一条未完成回合」的入口。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use meow_core::approval::{ApprovalDecision, ApprovalRequest, requires_approval};
use meow_core::governance::{Governance, GovernanceMode};
use meow_core::session_log::SessionLog;
use meow_core::tools::{ApprovalLogRecord, ReadOnlyRunner, ToolCallInput, ToolOutcome, ToolRunner};
use meow_core::tools_write::WriteRunner;
use meow_core::turn::{SubagentRoleConfig, TaskConfig, TurnHost, TurnOutcome, TurnPlan};
use meow_events::MeowEvent;
use meow_providers::net::{Client, NetError, ReqwestTransport};
use meow_session::env::format_iso_millis;
use meow_session::{CreateOptions, IdSource, RandomIds, SessionError, SessionStore, StoreEnv};
use serde_json::Value;

use crate::diagnostics_writer::{DiagnosticsWriter, TurnTraceInput};
use crate::events::EventHub;
use crate::mcp_tools::{McpTools, is_mcp_tool_name};
use crate::tool_media::MediaTools;
use crate::tool_misc::MiscTools;

/// `meow-tool-read` 真正实现的工具名。
///
/// 比 [`meow_core::tools::READ_ONLY_PARALLEL_TOOLS`] 窄：后者是 Node 的并发名单，
/// 其中的 `diagnostics` / `web_search` 等还没有 Rust 执行器，落到哪个 runner 都只会回
/// `Unknown tool`。分派以「执行器支持谁」为准。
const READ_TOOLS: [&str; 5] = ["list_dir", "read_file", "read_many", "glob", "grep"];

/// 宿主装配失败。（真实 HTTP 传输建不起来，或 MCP 连接层起不来。）
#[derive(Debug)]
pub enum HostError {
    Transport(NetError),
    Mcp(String),
}

impl fmt::Display for HostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => {
                write!(formatter, "cannot build the model transport: {error}")
            }
            Self::Mcp(error) => write!(formatter, "cannot start the MCP host: {error}"),
        }
    }
}

impl std::error::Error for HostError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::Mcp(_) => None,
        }
    }
}

/// 回合时钟：`Date.now()` 与 `new Date().toISOString()` 同源。
///
/// `now_ms` 在脚本化时钟里**不**前进（同一个增量里可能取多次），`now_iso` 每次调用前进
/// 一格——与 `meow_session::Clock` 的口径一致。
pub trait TurnClock: Send {
    fn now_ms(&self) -> f64;
    fn now_iso(&mut self) -> String;
}

/// 生产时钟：系统时间，毫秒精度。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemTurnClock;

fn system_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

impl TurnClock for SystemTurnClock {
    fn now_ms(&self) -> f64 {
        system_millis() as f64
    }

    fn now_iso(&mut self) -> String {
        format_iso_millis(system_millis())
    }
}

/// 可共享的中止旗标：宿主（`TurnHost::aborted`）与工具执行器（`ToolRunner::should_abort`）
/// 看的是同一份状态，外部控制器随时可以置位。
#[derive(Debug, Clone, Default)]
pub struct AbortFlag(Arc<AtomicBool>);

impl AbortFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn abort(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    pub fn is_aborted(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// 与工具执行面共享的同一份旗标（`run_command` 的 `signal` 就是它）。
    pub(crate) fn handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0)
    }
}

/// 审批决策出口。`approve` 只在 `approval_mode == "ask"` 且工具需要审批时被 core 调用；
/// 门禁、预览 diff、会话条目都在 core 里，宿主只回答「放行 / 拒绝」。
pub trait ApprovalPolicy: Send {
    fn decide(&mut self, request: &ApprovalRequest) -> ApprovalDecision;
}

impl<F> ApprovalPolicy for F
where
    F: FnMut(&ApprovalRequest) -> ApprovalDecision + Send,
{
    fn decide(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
        self(request)
    }
}

/// 自动放行（测试与非交互宿主用）。
#[derive(Debug, Default, Clone, Copy)]
pub struct AutoApprove;

impl ApprovalPolicy for AutoApprove {
    fn decide(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
        ApprovalDecision::Approved
    }
}

/// 一律拒绝。`ask` 模式下没有接交互审批时的安全默认值。
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAll;

impl ApprovalPolicy for DenyAll {
    fn decide(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
        ApprovalDecision::Denied { feedback: None }
    }
}

/// 子 Agent（`task`）的运行装配。
///
/// Node 把这些值散在 `AgentRuntime` 的字段里：`activeProfile.name`、
/// `effectiveSubagentLimit()`、`subagentBudget`、`sessionsDir`、`traceId`、档位的
/// `allowedSubagentTypes` 与当前计划。Rust 侧没有档位注册表，调用方按 Node 的
/// `agent-profiles` 填好后注入；`roles` 是 `agent_type` → 子 Agent 静态输入的映射。
#[derive(Debug, Clone)]
pub struct TaskRuntime {
    pub config: TaskConfig,
    pub roles: BTreeMap<String, SubagentRoleConfig>,
    /// 根 runtime 的档位工具白名单（Node `profileTools`）；`None` = 全部放行。
    pub profile_tools: Option<Vec<String>>,
    /// 根 runtime 当前服务商：工具目录按它的能力裁剪 `web_search`（会话切换模型后跟随）。
    pub root_provider: Option<serde_json::Value>,
}

impl TaskRuntime {
    pub fn new(
        config: TaskConfig,
        roles: impl IntoIterator<Item = (impl Into<String>, SubagentRoleConfig)>,
    ) -> Self {
        Self {
            config,
            roles: roles
                .into_iter()
                .map(|(name, role)| (name.into(), role))
                .collect(),
            profile_tools: None,
            root_provider: None,
        }
    }
}

/// meow-server 的回合宿主。
///
/// 事件直接写进本进程的 [`EventHub`]，`/event` 的补发 / 整流语义因此天然生效；
/// 模型传输默认用 `ReqwestTransport`（直连），测试用 [`ServerTurnHost::with_client`]
/// 注入桩传输。
/// 正在运行的子 Agent 的独立中止信号（agentId → token）。
///
/// 子 Agent 跑在父回合线程里，但 UI 的停止按钮是按 agentId 发的；这张表让
/// `/session/subagents/:id/abort` 能只掐子回合，不影响父回合。
struct ChildEntry {
    parent_session: String,
    token: meow_providers::net::CancelToken,
    steer_tx: std::sync::mpsc::SyncSender<meow_core::turn::SubagentSteer>,
    steer_rx: Option<std::sync::mpsc::Receiver<meow_core::turn::SubagentSteer>>,
}

/// 子 Agent 插话上限（Node `MAX_STEER_CHARS` / `MAX_PENDING_STEERS`）。
const MAX_STEER_CHARS: usize = 4_000;
const MAX_PENDING_STEERS: usize = 8;

/// `steer_child` 的拒绝原因（路由按 Node 的 `steerSubagent` 文案映射状态码）。
pub(crate) enum SteerChildError {
    NotFound,
    TooLong,
    TooMany,
}

fn child_cancels() -> &'static std::sync::Mutex<std::collections::HashMap<String, ChildEntry>> {
    static TABLE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ChildEntry>>,
    > = std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 取消一个正在运行的子 Agent；不在表里（已结束 / 不存在）返回 false。
pub(crate) fn cancel_child(agent_id: &str) -> bool {
    let (token, parent_session) = {
        let table = child_cancels()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match table.get(agent_id) {
            Some(entry) => (
                Some(entry.token.clone()),
                Some(entry.parent_session.clone()),
            ),
            None => (None, None),
        }
    };
    match token {
        Some(token) => {
            token.cancel();
            let mut event = serde_json::json!({
                "hook": "interrupt",
                "sessionId": agent_id,
                "reason": "user_abort",
                "source": "user",
            });
            if let Some(parent_session) = parent_session
                && let Some(object) = event.as_object_mut()
            {
                object.insert("parentSessionId".to_owned(), Value::from(parent_session));
            }
            let _ = crate::node_peer::run_hook("interrupt", event, None);
            true
        }
        None => false,
    }
}

/// 父回合「停止」：取消该会话下所有正在运行的子 Agent 的流。
///
/// 子 Agent 跑在父回合线程里，但流式请求只认自己的 `CancelToken`；只置父回合的
/// `AbortFlag` 要等子回合当前流结束才会被发现，界面看起来像停不下来。
pub(crate) fn cancel_children_of(session_id: &str) -> usize {
    let cancelled: Vec<(String, String)> = {
        let table = child_cancels()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut cancelled = Vec::new();
        for (agent_id, entry) in table.iter() {
            if entry.parent_session == session_id {
                entry.token.cancel();
                cancelled.push((agent_id.clone(), entry.parent_session.clone()));
            }
        }
        cancelled
    };
    for (agent_id, parent_session) in &cancelled {
        let _ = crate::node_peer::run_hook(
            "interrupt",
            serde_json::json!({
                "hook": "interrupt",
                "sessionId": agent_id,
                "reason": "user_abort",
                "source": "user",
                "parentSessionId": parent_session,
            }),
            None,
        );
    }
    cancelled.len()
}

/// 取一个正在运行的子 Agent 的中止信号（后台线程用它接住 `/subagents/:id/abort`）。
pub(crate) fn child_token(agent_id: &str) -> Option<meow_providers::net::CancelToken> {
    child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(agent_id)
        .map(|entry| entry.token.clone())
}

/// 后台子 Agent 结束后回收登记（前台由 `child_finished` 做同一件事）。
pub(crate) fn background_live() -> u32 {
    BACKGROUND_LIVE.load(std::sync::atomic::Ordering::SeqCst)
}

fn background_live_add(delta: i32) {
    loop {
        let current = BACKGROUND_LIVE.load(std::sync::atomic::Ordering::SeqCst);
        let next = if delta >= 0 {
            current.saturating_add(delta as u32)
        } else {
            current.saturating_sub((-delta) as u32)
        };
        if BACKGROUND_LIVE
            .compare_exchange(
                current,
                next,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            return;
        }
    }
}

static BACKGROUND_LIVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) fn child_forget(agent_id: &str) {
    child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(agent_id);
}

/// 这个子 Agent 现在是否正在跑（`/session/subagents/:id/messages` 的 `live`）。
pub(crate) fn child_is_running(agent_id: &str) -> bool {
    child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains_key(agent_id)
}

/// 某条会话是否还有正在运行的子 Agent（Node `hasLiveSubagents` 的会话级版本）。
pub(crate) fn has_live_children(parent_session: &str) -> bool {
    child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .any(|entry| entry.parent_session == parent_session)
}

/// 某条会话是否还有未退出的后台 `run_command` job（Node `hasBackgroundWork` 的一部分）。
pub(crate) fn has_background_jobs(session_id: &str) -> bool {
    tracked_jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .any(|job| job.session_id == session_id)
}

/// 子宿主启动时取走插话通道的另一半。
pub(crate) fn child_steer_receiver(
    agent_id: &str,
) -> Option<std::sync::mpsc::Receiver<meow_core::turn::SubagentSteer>> {
    child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_mut(agent_id)?
        .steer_rx
        .take()
}

/// `POST /session/subagents/:id/steer` 的投递端：把消息送进正在跑的子 Agent。
///
/// 校验顺序对齐 Node `steerSubagent` / `enqueueSteer`：找不到子 Agent（或不属于当前父会话）
/// → `NotFound`；消息超长 → `TooLong`；待注入队列满 → `TooMany`。
pub(crate) fn steer_child(
    agent_id: &str,
    parent_session: &str,
    text: &str,
) -> Result<(String, String), SteerChildError> {
    let mut table = child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(entry) = table.get(agent_id) else {
        return Err(SteerChildError::NotFound);
    };
    if entry.parent_session != parent_session {
        return Err(SteerChildError::NotFound);
    }
    if text.encode_utf16().count() > MAX_STEER_CHARS {
        return Err(SteerChildError::TooLong);
    }
    let steer_id = meow_session::IdSource::next_uuid(&mut meow_session::RandomIds::default());
    let message = meow_core::turn::SubagentSteer {
        id: steer_id.clone(),
        text: text.to_owned(),
    };
    match entry.steer_tx.try_send(message) {
        Ok(()) => Ok((steer_id, entry.parent_session.clone())),
        Err(std::sync::mpsc::TrySendError::Full(_)) => Err(SteerChildError::TooMany),
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
            table.remove(agent_id);
            Err(SteerChildError::NotFound)
        }
    }
}

/// 回合循环每轮写入的上下文用量；`context_status` 工具从这里读实时值。
pub type ContextUsageCell = Arc<std::sync::Mutex<Option<meow_tool_misc::misc::ContextUsage>>>;

/// 启动后台子 Agent 需要的宿主侧上下文（`run_job` 装配）。
#[derive(Clone)]
pub struct BackgroundContext {
    pub approvals: Arc<crate::approvals::ApprovalBroker>,
    pub runtime_state: SharedRuntime,
    /// 完成后把结算送回父会话线程（写盘 + 广播都在那条线程上做，避免并发写会话文件）。
    pub sink: Arc<dyn Fn(meow_core::turn::BackgroundCompletion) + Send + Sync>,
    /// 前台并行 task：不写后台注记、不计后台并发位，结算直接回给等待的父回合。
    pub foreground: bool,
}

/// 后台子 Agent 的完成结算（等待方与写盘方共用；条目写盘后回收）。
fn background_done() -> &'static (
    std::sync::Mutex<std::collections::HashMap<String, meow_core::turn::BackgroundCompletion>>,
    std::sync::Condvar,
) {
    static DONE: std::sync::OnceLock<(
        std::sync::Mutex<std::collections::HashMap<String, meow_core::turn::BackgroundCompletion>>,
        std::sync::Condvar,
    )> = std::sync::OnceLock::new();
    DONE.get_or_init(|| {
        (
            std::sync::Mutex::new(std::collections::HashMap::new()),
            std::sync::Condvar::new(),
        )
    })
}

pub(crate) fn note_background_completion(completion: &meow_core::turn::BackgroundCompletion) {
    let (table, ready) = background_done();
    table
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(completion.agent_id.clone(), completion.clone());
    ready.notify_all();
}

pub(crate) fn forget_background_completion(agent_id: &str) {
    let (table, _) = background_done();
    table
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(agent_id);
}

pub struct ServerTurnHost {
    events: Arc<EventHub>,
    client: Client,
    clock: Box<dyn TurnClock>,
    ids: Box<dyn IdSource + Send>,
    approval: Box<dyn ApprovalPolicy>,
    abort: AbortFlag,
    /// 流式请求的中止信号（`host.cancel_token()`；未接时只能等这一轮流完）。
    cancel: Option<meow_providers::net::CancelToken>,
    trace_id: Option<String>,
    /// 当前会话 id：子 Agent 的中止登记按它会话归档，父回合「停止」时能一起取消。
    session_id: Option<String>,
    /// `context_status` 的实时用量单元（run_job 建好同时交给 host 与 runner）。
    context_usage_cell: Option<ContextUsageCell>,
    /// 后台子 Agent 的宿主上下文（审批 broker / 共享 runtime / 结算出口）。
    background: Option<BackgroundContext>,
    /// `context_status action=compact` 的请求位（runner 的工具置位、回合线程消费）。
    manual_compaction: Option<Arc<std::sync::atomic::AtomicBool>>,
    task: Option<TaskRuntime>,
    subagent_env: Option<Box<dyn FnMut() -> StoreEnv + Send>>,
    mcp: Option<Arc<McpTools>>,
    governance: Option<Governance>,
    /// 溢出降级梯子把旧工具输出落盘时用的工作区（`persistToolOutput` 的相对路径基准）。
    workspace: Option<std::path::PathBuf>,
    /// 跨回合的 runtime 状态（Node 里 `AgentRuntime` 的字段）：落盘 locator 表与压缩熔断计数。
    runtime: Option<SharedRuntime>,
    /// 本回合内的 locator 表（没有共享状态时的兜底）。
    shrink_spills: std::collections::HashMap<String, String>,
    /// 诊断写入侧：span 与提示词轨迹写进 `AppState.inner.diagnostics`（见
    /// [`DiagnosticsWriter`]）。`with_diagnostics` 接线；没接时写一个私有环。
    diagnostics: DiagnosticsWriter,
    /// 会话模式（`default` / `plan` / `goal`）：计划新鲜度的建清单提醒在 plan 模式跳过。
    chat_mode: String,
    /// 当前审批模式（`ask` / `auto` / `read-only` / `full`）：插件 hook context 的
    /// `permissionMode`（Node `hookContext`）。
    approval_mode: String,
    /// 侧栏会话：事件广播时追加 `side: true`（↔ Node `broadcast({ ...event, side: true })`）。
    side: bool,
}

/// 跨回合的 runtime 状态（每个会话一份，挂在会话线程上）。
#[derive(Debug, Default)]
pub struct RuntimeState {
    /// `this.shrinkSpills`：callId → locator，同一份输出只落一次盘。
    pub shrink_spills: std::collections::HashMap<String, String>,
    /// `localCompactionFailures` / `compactionCooldownUntil`。
    pub compaction: meow_core::compaction_hook::CompactionHealth,
    /// `compactionFailureStreak`：连续两次失败才进冷却。
    pub compaction_streak: u8,
    /// 后台预热压缩的状态机（`warmupCompaction` / `warmupFailures` /
    /// `compactionCooldownUntil` / `lastCompactionAt` / `rapidRefills`）。
    pub warmup: meow_core::compaction_hook::WarmupState,
    /// 本会话内被写/改过的文件（`mentionPathKey` 归一）：@ 去重占位对这些路径失效，
    /// 必须重新注入最新内容；重新注入成功后从集合移除。
    pub mutated_paths: std::collections::HashSet<String>,
    /// 压缩质量观测窗口（Node `this.compactionQuality`）：压缩前碰过的路径 + 重读命中。
    pub compaction_quality: Option<meow_core::compaction_hook::CompactionQualityState>,
    /// 首条用户消息的标题素材（Node `this.pendingTitle`）：后台子 Agent 还活着时先暂缓生成。
    pub pending_title: Option<String>,
    /// 记忆蒸馏游标：已处理到 `session.messages` 的第几条（`None` = 未知，等价 Node 的 -1）。
    pub memory_cursor: Option<i64>,
    /// 未达到蒸馏阈值的完成回合数。
    pub memory_pending_turns: u32,
    /// 蒸馏完成后的 `[memory]` 通知：下一条用户请求前注入 context_note。
    pub memory_notice_pending: Option<String>,
    /// 蒸馏请求在途（单飞）。
    pub memory_busy: bool,
}

pub type SharedRuntime = std::sync::Arc<std::sync::Mutex<RuntimeState>>;

impl RuntimeState {
    /// 记一次本地压缩的结果（`runtime.ts:7750-7772`）：成功清零，失败计数，
    /// 连续两次失败进入 10 分钟冷却。
    pub fn record_compaction(&mut self, succeeded: bool, now_ms: f64) {
        if succeeded {
            self.compaction.failures = 0;
            self.compaction_streak = 0;
            return;
        }
        self.compaction.failures = self.compaction.failures.saturating_add(1);
        self.compaction_streak = self.compaction_streak.saturating_add(1);
        if self.compaction_streak >= 2 {
            self.compaction.cooldown_until_ms =
                now_ms + meow_core::compaction_hook::COMPACTION_COOLDOWN_MS;
            self.compaction_streak = 0;
        }
    }
}

impl ServerTurnHost {
    /// 生产装配：真实 HTTP 传输，代理取当前 `RuntimeSettings`（`PUT /config/proxy` 后
    /// 新建的宿主生效；Node 的 dispatcher 同样在下次请求时生效）。
    pub fn new(events: Arc<EventHub>) -> Result<Self, HostError> {
        let settings = crate::runtime_settings::RuntimeSettings::shared();
        let proxy =
            crate::settings_bridge::proxy_url(&settings, None, &|key| std::env::var(key).ok());
        let transport = ReqwestTransport::new(proxy.as_deref()).map_err(HostError::Transport)?;
        Ok(Self::with_client(events, Client::new(Arc::new(transport))))
    }

    /// 注入传输（端到端测试 / 离线宿主）。
    pub fn with_client(events: Arc<EventHub>, client: Client) -> Self {
        Self {
            events,
            client,
            clock: Box::new(SystemTurnClock),
            ids: Box::new(RandomIds::default()),
            approval: Box::new(DenyAll),
            abort: AbortFlag::new(),
            cancel: None,
            trace_id: None,
            session_id: None,
            context_usage_cell: None,
            background: None,
            manual_compaction: None,
            task: None,
            subagent_env: None,
            mcp: None,
            governance: None,
            workspace: None,
            runtime: None,
            shrink_spills: std::collections::HashMap::new(),
            diagnostics: DiagnosticsWriter::detached(),
            chat_mode: "chat".to_owned(),
            approval_mode: "ask".to_owned(),
            side: false,
        }
    }

    /// 标记这是侧栏会话：所有事件追加 `side: true`（前端据此与主会话分流）。
    pub fn with_side(mut self, side: bool) -> Self {
        self.side = side;
        self
    }

    /// 会话模式（`default` / `plan` / `goal`）：由回合入口按 `session_settings.mode` 传入。
    pub fn with_chat_mode(mut self, chat_mode: &str) -> Self {
        self.chat_mode = chat_mode.to_owned();
        self
    }

    /// 审批模式：插件 hook context 的 `permissionMode`。
    pub fn with_approval_mode(mut self, approval_mode: &str) -> Self {
        self.approval_mode = approval_mode.to_owned();
        self
    }

    /// 回合开始时刷新 hook context 里的两个模式（同一个 host 跨回合复用时）。
    pub fn set_hook_modes(&mut self, approval_mode: &str, chat_mode: &str) {
        self.approval_mode = approval_mode.to_owned();
        self.chat_mode = chat_mode.to_owned();
    }

    /// 当前会话 id：父回合「停止」时按它取消仍在跑的子 Agent。
    pub fn with_session_id(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_owned());
        self
    }

    /// 上下文用量的共享单元：回合循环写、`context_status` 读。
    pub fn with_context_usage_cell(mut self, cell: ContextUsageCell) -> Self {
        self.context_usage_cell = Some(cell);
        self
    }

    /// 后台子 Agent 的宿主上下文（审批 / 共享 runtime / 结算出口）。
    pub fn with_background_context(mut self, background: BackgroundContext) -> Self {
        self.background = Some(background);
        self
    }

    /// `context_status action=compact` 的请求位。
    pub fn with_manual_compaction_cell(mut self, flag: Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.manual_compaction = Some(flag);
        self
    }

    /// 接上进程级诊断缓冲（`AppState.inner.diagnostics`）：`/diagnostics/*` 读取的就是它。
    ///
    /// 生产装配在 `AppState::turn_host` 调一次；测试用 `ServerTurnHost::with_client(...)`
    /// 后接自己的环。不接时本宿主写私有环（行为不变，只是路由看不到）。
    pub fn with_diagnostics(
        mut self,
        ring: std::sync::Arc<meow_core::diagnostics::TraceRing>,
    ) -> Self {
        self.diagnostics = DiagnosticsWriter::new(ring);
        self
    }

    /// 挂上跨回合的 runtime 状态（落盘 locator 表 + 压缩熔断计数）。
    pub fn with_runtime(mut self, runtime: SharedRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// 落盘基准工作区（抽尾档把超长工具输出存进 `.meowcode/tool-output/`）。
    pub fn with_workspace(mut self, workspace: impl AsRef<std::path::Path>) -> Self {
        self.workspace = Some(workspace.as_ref().to_path_buf());
        self
    }

    pub fn with_clock(mut self, clock: Box<dyn TurnClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_ids(mut self, ids: Box<dyn IdSource + Send>) -> Self {
        self.ids = ids;
        self
    }

    pub fn with_approval(mut self, approval: Box<dyn ApprovalPolicy>) -> Self {
        self.approval = approval;
        self
    }

    /// 与 Node 的 `broadcast({ ...event, traceId })` 一致：有 trace 时每条帧都带上。
    pub fn with_trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.trace_id = Some(trace_id.into());
        self
    }

    /// 中止旗标：交给外部控制器，与 [`HostToolRunner`] 共享。
    pub fn abort_flag(&self) -> AbortFlag {
        self.abort.clone()
    }

    /// 注入中止旗标：交互审批要轮询同一份旗标，所以由装配方先建再交进来。
    pub fn with_abort(mut self, abort: AbortFlag) -> Self {
        self.abort = abort;
        self
    }

    /// 接上传输层取消信号：`POST /session/abort` 置位后，正在进行的流立即中断。
    pub fn with_cancel_token(mut self, cancel: meow_providers::net::CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// 接上 `task` 子 Agent：注入准入参数与各角色的静态输入后，`task` 走 core 的派发，
    /// 不再落到 runner 的 `Unknown tool`。
    pub fn with_task_runtime(mut self, task: TaskRuntime) -> Self {
        self.task = Some(task);
        self
    }

    /// 子会话的存储环境（脚本化 id / 时钟）。契约测试用它回放录制里的序列，
    /// 生产不注入时用 `SessionStore::create` 的默认随机 id 与系统时钟。
    pub fn with_subagent_env(mut self, env: Box<dyn FnMut() -> StoreEnv + Send>) -> Self {
        self.subagent_env = Some(env);
        self
    }

    /// 接上 MCP：工具注册与路由都交给 [`McpTools`]（调用方已经连好）。
    pub fn with_mcp(mut self, mcp: McpTools) -> Self {
        self.mcp = Some(Arc::new(mcp));
        self
    }

    /// 接上治理层（`AgentRuntime.workflow`）：admit 门禁、tier/frontier 从此生效。
    ///
    /// 状态跨回合存活（Node 的 runtime 常驻），宿主每回合重建时由装配方保管并在
    /// 回合结束后用 [`Self::take_governance`] 取回。
    pub fn with_governance(mut self, governance: Governance) -> Self {
        self.governance = Some(governance);
        self
    }

    /// 把治理状态从宿主里取出来（回合结束后的归还通道）。
    pub fn take_governance(&mut self) -> Option<Governance> {
        self.governance.take()
    }

    /// 宿主启动时连接 MCP：`readMcpConfig({ workspace, homeDir })` → `McpManager.start`。
    ///
    /// 与 Node 的 `createPluginSystem` 同口径（`src/plugins/index.ts:53-74`），只是这里
    /// 同步等连接完成——首个模型请求前工具必须已经注册好（`runtime.ts:10015`）。
    pub fn with_mcp_config(
        mut self,
        workspace: impl AsRef<Path>,
        home_dir: impl AsRef<Path>,
    ) -> Result<Self, HostError> {
        let mcp =
            McpTools::connect(workspace.as_ref(), home_dir.as_ref()).map_err(HostError::Mcp)?;
        self.mcp = Some(Arc::new(mcp));
        Ok(self)
    }

    /// 当前接上的 MCP 宿主（状态 / 诊断 / 契约测试用）。
    pub fn mcp(&self) -> Option<&Arc<McpTools>> {
        self.mcp.as_ref()
    }

    /// 模型可见的工具表：内置定义 + `admit`（治理开启时）+ MCP 的可见动态定义。
    ///
    /// 对齐 `runtime.ts:2169` 的 `[...base, admitToolDefinition]` 与 `:2193-2196` 的
    /// `[...combined, ...pluginTools]`：admit 插在内置与 MCP 之间。Node 的挂载条件还有
    /// `enableTaskTool`（默认 true）；Rust 侧生产工具目录还没接 task 定义（见
    /// `routes_prompt` 的 `EXECUTABLE_TOOLS`），这里只按治理模式判。deferred 的
    /// MCP 工具不在这里——它们要先经 `tool_search` 提升（`src/agent/tools.ts:1232`）。
    pub fn tools(&self, base: Vec<Value>) -> Vec<Value> {
        let mut tools = base;
        if let Some(governance) = &self.governance {
            if governance.mode() != GovernanceMode::Off {
                tools.push(meow_core::governance::admit_tool_definition());
            }
        }
        if let Some(mcp) = &self.mcp {
            tools.extend(mcp.definitions());
        }
        tools
    }

    /// 按会话工作区与审批模式装配工具执行器。`full` 放开工作区外的路径，
    /// `read-only` 拒绝写类工具（文案与 `runtime.ts` 一致）。
    pub fn runner(&self, workspace: impl AsRef<Path>, approval_mode: &str) -> HostToolRunner {
        let mut runner = HostToolRunner::new(workspace, approval_mode, self.abort.clone());
        runner.events = Some(Arc::clone(&self.events));
        runner.trace_id = self.trace_id.clone();
        runner.diagnostics = Some(self.diagnostics.clone());
        runner.side = self.side;
        runner.mcp = self.mcp.clone();
        runner.runtime = self.runtime.clone();
        runner.misc = runner
            .misc
            .clone()
            .with_lsp_diagnostics()
            .with_tool_search(runner.mcp.clone());
        runner
    }
}

impl TurnHost for ServerTurnHost {
    fn run_hook(&self, name: &str, mut event: Value) -> Option<Value> {
        // Node 的 `hookScopeFields`：根 runtime 也带 `rootSessionId`（= 自己的会话 id）；
        // 子 Agent 的作用域字段由 core 的 `SubagentHost` 补齐。
        if let Some(session_id) = event
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            && let Some(object) = event.as_object_mut()
            && !object.contains_key("rootSessionId")
        {
            object.insert("rootSessionId".to_owned(), Value::from(session_id));
        }
        // Node 的 `hookContext`：插件（claude-code-hooks 等）用这两个字段推导
        // `permission_mode` 等外部协议字段。
        let context = serde_json::json!({
            "permissionMode": &self.approval_mode,
            "chatMode": &self.chat_mode,
        });
        crate::node_peer::run_hook(name, event, Some(context))
    }

    fn hooks_enabled(&self) -> bool {
        crate::node_peer::url().is_some()
    }

    fn has_hooks(&self, name: &str) -> bool {
        crate::node_peer::has_hook(name)
    }

    fn tool_requires_approval(&self, tool: &str) -> bool {
        crate::tool_authoring::requires_approval(tool)
            || crate::node_peer::dynamic_tool_approval(tool) == Some(true)
    }

    fn within_plans_dir(&self, tool: &str, input: &Value) -> bool {
        let Some(workspace) = self.workspace.as_deref() else {
            return false;
        };
        let empty = serde_json::Map::new();
        let args = input.as_object().unwrap_or(&empty);
        crate::tool_exec::within_plans_dir(workspace, tool, args).is_some()
    }

    fn fallback_candidates(&self, current_provider_id: &str) -> Vec<Value> {
        let settings = crate::runtime_settings::RuntimeSettings::shared();
        let providers = crate::provider_registry::providers();
        crate::settings_bridge::fallback_candidates(&settings, &providers, current_provider_id)
    }

    /// 旧工具输出落盘（`persistToolOutput`）：相对工作区的路径，摘录里据此提示可 `read_file` 找回。
    fn spill_tool_output(&mut self, tool: &str, content: &str) -> Option<String> {
        let workspace = self.workspace.as_ref()?;
        let workspace = workspace.to_str()?;
        meow_mcp::output::persist_tool_output(workspace, tool, content).ok()
    }

    /// 溢出降级梯子的前两档：投影 + 抽尾，落盘 locator 表跨回合保留。
    fn lighten_on_overflow(
        &mut self,
        messages: &[serde_json::Value],
        stage: u8,
        protocol: &str,
    ) -> Option<meow_core::escalation::Escalation> {
        let shared = self.runtime.clone();
        let mut spills = match shared.as_ref() {
            Some(runtime) => std::mem::take(
                &mut runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .shrink_spills,
            ),
            None => std::mem::take(&mut self.shrink_spills),
        };
        let outcome = meow_core::escalation::lighten(self, messages, stage, protocol, &mut spills);
        match shared.as_ref() {
            Some(runtime) => {
                runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .shrink_spills = spills;
            }
            None => self.shrink_spills = spills,
        }
        outcome
    }

    fn compaction_health(&self) -> meow_core::compaction_hook::CompactionHealth {
        match self.runtime.as_ref() {
            Some(runtime) => {
                runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .compaction
            }
            None => meow_core::compaction_hook::CompactionHealth::default(),
        }
    }

    /// `takeReadyWarmup(session)`：一次性取走已就绪的预热摘要。
    fn take_ready_warmup(
        &mut self,
        session_id: &str,
    ) -> Option<meow_core::compaction_hook::WarmupCompaction> {
        let runtime = self.runtime.as_ref()?;
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warmup
            .take_ready(session_id)
    }

    /// `maybeStartCompactionWarmup` 的闸门：阈值、槽位、失败冷却与 rapid-refill 计数。
    fn warmup_gate(
        &mut self,
        input: &meow_core::compaction_hook::WarmupGateInput,
    ) -> meow_core::compaction_hook::WarmupDecision {
        let Some(runtime) = self.runtime.as_ref() else {
            return meow_core::compaction_hook::WarmupDecision::Skip(
                meow_core::compaction_hook::WarmupSkip::Unsupported,
            );
        };
        let clock = &self.clock;
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warmup
            .evaluate(input, &mut || clock.now_ms())
    }

    fn warmup_begin(&mut self, slot: meow_core::compaction_hook::WarmupSlot) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warmup
            .begin(slot);
    }

    fn warmup_ready(&mut self, summary: String) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warmup
            .mark_ready(summary);
    }

    fn warmup_failed(&mut self) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let clock = &self.clock;
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warmup
            .mark_failed(&mut || clock.now_ms());
    }

    fn warmup_cancel(&mut self) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warmup
            .cancel();
    }

    fn note_compaction(&mut self, now_ms: f64) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .warmup
            .note_compaction(now_ms);
    }

    fn set_compaction_quality(
        &mut self,
        compaction_id: &str,
        paths: Vec<String>,
        window_turns: u8,
    ) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .compaction_quality = Some(meow_core::compaction_hook::CompactionQualityState::new(
            compaction_id,
            paths,
            window_turns,
        ));
    }

    fn note_compaction_reread(&mut self, cwd: &str, target: &str) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        if let Some(quality) = runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .compaction_quality
            .as_mut()
        {
            quality.note_reread(cwd, target);
        }
    }

    fn tick_compaction_quality(
        &mut self,
    ) -> Option<meow_core::compaction_hook::CompactionQualityReport> {
        let runtime = self.runtime.as_ref()?;
        let mut state = runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let report = state.compaction_quality.as_mut()?.tick()?;
        state.compaction_quality = None;
        Some(report)
    }

    /// `this.auxProvider()`：辅助模型只认设置里的 id 与进程内 provider 表，
    /// 未配置 / 已停用时返回 `None`（回退回合主 provider）。
    fn aux_provider(&self) -> Option<Value> {
        let aux_id = crate::runtime_settings::RuntimeSettings::shared().aux_provider()?;
        crate::provider_registry::providers()
            .into_iter()
            .find(|provider| {
                provider.get("id").and_then(Value::as_str) == Some(aux_id.as_str())
                    && provider.get("enabled").and_then(Value::as_bool) != Some(false)
            })
    }

    /// `localCompactionFailures` 的成功清零 / 失败计数与冷却（`runtime.ts:7750-7772`）。
    fn record_compaction(&mut self, succeeded: bool) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let now_ms = self.now_ms();
        runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_compaction(succeeded, now_ms);
    }

    /// 断流重连的真实退避（`agent-loop.ts:211`）：2s / 4s / 8s / 16s。
    fn wait_for_reconnect<'a>(
        &'a mut self,
        delay_ms: f64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
        Box::pin(async move {
            let millis = if delay_ms.is_finite() && delay_ms > 0.0 {
                delay_ms as u64
            } else {
                0
            };
            // 停止按钮要能打断退避等待：分段睡，每 100ms 看一次中止旗标。
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(millis);
            let abort = self.abort.clone();
            let cancel = self.cancel.clone();
            while tokio::time::Instant::now() < deadline {
                if abort.is_aborted()
                    || cancel
                        .as_ref()
                        .is_some_and(meow_providers::net::CancelToken::is_cancelled)
                {
                    return;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::sleep(remaining.min(std::time::Duration::from_millis(100))).await;
            }
        })
    }

    fn emit(&mut self, event: MeowEvent) {
        // 诊断先看原始事件：类型化的 `sessionId` / `callId` 比序列化后的 Value 稳定。
        self.diagnostics.on_event(&event);
        // 先按事件的 JS 文本还原成 Value：整数保持整数（`8000` 不会变成 `8000.0`），
        // 键序由 preserve_order 保留。指数写法的极端数字会归一，见模块文档的缺口 2。
        let mut value: Value = serde_json::from_str(&event.to_json_string())
            .expect("MeowEvent::to_json_string always produces valid JSON");
        if let Some(object) = value.as_object_mut() {
            if let Some(trace_id) = self.trace_id.as_deref() {
                object.insert("traceId".to_owned(), Value::from(trace_id));
            }
            if self.side {
                object.insert("side".to_owned(), Value::Bool(true));
            }
        }
        self.events.publish(&value);
    }

    fn live_events(&self) -> Option<Arc<dyn Fn(MeowEvent) + Send + Sync>> {
        // 与 `emit` 同一套线上形状：诊断先看原始事件，traceId / side 后补，再进广播中心。
        let events = Arc::clone(&self.events);
        let diagnostics = self.diagnostics.clone();
        let trace_id = self.trace_id.clone();
        let side = self.side;
        Some(Arc::new(move |event: MeowEvent| {
            diagnostics.on_event(&event);
            let mut value: Value = serde_json::from_str(&event.to_json_string())
                .expect("MeowEvent::to_json_string always produces valid JSON");
            if let Some(object) = value.as_object_mut() {
                if let Some(trace_id) = trace_id.as_deref() {
                    object.insert("traceId".to_owned(), Value::from(trace_id));
                }
                if side {
                    object.insert("side".to_owned(), Value::Bool(true));
                }
            }
            events.publish(&value);
        }))
    }

    fn now_ms(&self) -> f64 {
        self.clock.now_ms()
    }

    fn now_iso(&mut self) -> String {
        self.clock.now_iso()
    }

    fn next_uuid(&mut self) -> String {
        let uuid = self.ids.next_uuid();
        // `turn.rs:500` 在每次请求前先取尝试 id：诊断把它当 `roundId`（与 `usage` 事件一致）。
        self.diagnostics.note_uuid(&uuid);
        uuid
    }

    fn aborted(&self) -> bool {
        self.abort.is_aborted()
    }

    fn cancel_token(&self) -> Option<meow_providers::net::CancelToken> {
        self.cancel.clone()
    }

    fn client(&self) -> Client {
        // core 每次真正发请求前都会取 client（`turn.rs:515`）：llm span 与提示词轨迹从这里开。
        self.diagnostics.on_request_start();
        self.client.clone()
    }

    fn approve(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
        self.approval.decide(request)
    }

    /// `ask_user`：登记到进程级挂起表后阻塞，直到 `POST /session/answer` 送达或回合中止。
    ///
    /// 中止时按 Node 的口径回一组空答案（`runtime.ts:2802` 的 `questions.map(() => "")`），
    /// 回合继续把「（未回答）」写进工具结果，而不是直接退出。
    fn ask(
        &mut self,
        session_id: &str,
        call_id: &str,
        questions: &[meow_events::AskUserQuestion],
    ) -> Vec<String> {
        let empty = || questions.iter().map(|_| String::new()).collect::<Vec<_>>();
        if self.abort.is_aborted() {
            return empty();
        }
        let broker = crate::ask_broker::shared();
        let receiver = broker.register_ask(Some(session_id), call_id, questions.to_vec());
        let abort = self.abort.clone();
        match crate::ask_broker::wait(&receiver, || abort.is_aborted()) {
            Some(mut answers) => {
                // 少传的答案补空串（Node 用 `answers[index]?.trim() || "（未回答）"` 兜底）
                answers.resize(questions.len(), String::new());
                answers
            }
            None => {
                broker.forget(call_id);
                empty()
            }
        }
    }

    fn task_config(&self) -> Option<TaskConfig> {
        self.task.as_ref().map(|task| task.config.clone())
    }

    fn chat_mode(&self) -> &str {
        &self.chat_mode
    }

    fn child_cancel(&mut self, agent_id: &str) -> Option<meow_providers::net::CancelToken> {
        let token = meow_providers::net::CancelToken::new();
        let (steer_tx, steer_rx) = std::sync::mpsc::sync_channel(MAX_PENDING_STEERS);
        child_cancels()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                agent_id.to_owned(),
                ChildEntry {
                    parent_session: self.session_id.clone().unwrap_or_default(),
                    token: token.clone(),
                    steer_tx,
                    steer_rx: Some(steer_rx),
                },
            );
        Some(token)
    }

    fn child_steer(
        &mut self,
        agent_id: &str,
    ) -> Option<std::sync::mpsc::Receiver<meow_core::turn::SubagentSteer>> {
        child_steer_receiver(agent_id)
    }

    fn resolve_subagent_provider(&self, provider_id: &str) -> Option<serde_json::Value> {
        crate::provider_registry::providers()
            .into_iter()
            .find(|provider| {
                provider.get("id").and_then(serde_json::Value::as_str) == Some(provider_id)
                    && provider.get("enabled").and_then(serde_json::Value::as_bool) != Some(false)
            })
    }

    fn take_manual_compaction(&mut self) -> bool {
        self.manual_compaction
            .as_ref()
            .is_some_and(|flag| flag.swap(false, std::sync::atomic::Ordering::SeqCst))
    }

    fn note_context_usage(&mut self, usage: meow_core::turn::ContextUsageSnapshot) {
        let Some(cell) = &self.context_usage_cell else {
            return;
        };
        let value = meow_tool_misc::misc::ContextUsage {
            used_tokens: usage.used_tokens,
            context_window: usage.context_window,
            source: if usage.source_usage {
                "usage".to_owned()
            } else {
                "estimate".to_owned()
            },
            breakdown: meow_tool_misc::misc::ContextBreakdown {
                system: usage.system_tokens,
                tools: usage.tool_tokens,
                skills: 0.0,
                messages: usage.message_tokens,
                other: 0.0,
            },
            message_detail: None,
            recommended_compaction: false,
        };
        *cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(value);
    }

    fn spawn_background_subagent(
        &mut self,
        request: meow_core::turn::BackgroundSubagentRequest,
    ) -> bool {
        let Some(mut context) = self.background.clone() else {
            return false;
        };
        context.foreground = false;
        let events = self.events.clone();
        let name = format!(
            "meow-bg-{}",
            &request.agent_id[..request.agent_id.len().min(8)]
        );
        let spawned = std::thread::Builder::new()
            .name(name)
            .spawn(move || run_background_child(events, context, request))
            .is_ok();
        if spawned {
            background_live_add(1);
        }
        spawned
    }

    fn cancel_child_agent(&mut self, agent_id: &str) -> bool {
        cancel_child(agent_id)
    }

    fn background_subagents_live(&self) -> u32 {
        background_live()
    }

    fn spawn_foreground_subagent(
        &mut self,
        request: meow_core::turn::BackgroundSubagentRequest,
    ) -> Option<std::sync::mpsc::Receiver<meow_core::turn::BackgroundCompletion>> {
        let mut context = self.background.clone()?;
        context.foreground = true;
        let (sender, receiver) = std::sync::mpsc::channel();
        context.sink = Arc::new(move |completion| {
            let _ = sender.send(completion);
        });
        let events = self.events.clone();
        let name = format!(
            "meow-fg-{}",
            &request.agent_id[..request.agent_id.len().min(8)]
        );
        std::thread::Builder::new()
            .name(name)
            .spawn(move || run_background_child(events, context, request))
            .ok()?;
        Some(receiver)
    }

    fn wait_background_completion(
        &mut self,
        summary: &meow_session::SubagentSummary,
        timeout_ms: u64,
    ) -> Option<meow_core::turn::BackgroundCompletion> {
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(timeout_ms.clamp(1, 300_000));
        let (table, ready) = background_done();
        let mut done = table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(completion) = done.get(&summary.agent_id) {
                return Some(completion.clone());
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = ready
                .wait_timeout(done, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            done = guard;
        }
    }

    fn child_finished(&mut self, agent_id: &str) {
        child_cancels()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(agent_id);
    }

    fn subagent_role_config(&self, agent_type: &str) -> Option<SubagentRoleConfig> {
        self.task
            .as_ref()
            .and_then(|task| task.roles.get(agent_type).cloned())
    }

    fn create_subagent_store(
        &mut self,
        path: &Path,
        cwd: &str,
        options: &CreateOptions,
    ) -> Result<SessionStore, String> {
        let env = match self.subagent_env.as_mut() {
            Some(factory) => factory(),
            None => StoreEnv::default(),
        };
        SessionStore::create_with(path, cwd, options, env).map_err(|error| error.to_string())
    }

    fn governance(&mut self) -> Option<&mut Governance> {
        self.governance.as_mut()
    }
}

/// 本会话用户显式附加过的文件 / 文件夹路径 → 只读工具的可读根。
///
/// 对齐 Node `runtime.ts` 的 `turnReadRoots = collectAttachmentRoots(session.effectiveMessages)`：
/// 历史消息里已经有当前用户消息，这里额外把 `current_text` 也算进去（Rust 主回合在
/// `TurnPlan` 里传正文，调用方拿到的历史不一定已包含它）。
pub fn attachment_read_roots(messages: &[Value], current_text: &str) -> Vec<String> {
    let platform = if cfg!(windows) {
        meow_mentions::Platform::Win32
    } else {
        meow_mentions::Platform::Posix
    };
    let mut roots = meow_mentions::collect_attachment_roots(messages, platform);
    if !current_text.trim().is_empty() {
        let current = [serde_json::json!({ "role": "user", "content": current_text })];
        for root in meow_mentions::collect_attachment_roots(&current, platform) {
            let key = meow_mentions::mention_path_key(&root, platform);
            if !roots
                .iter()
                .any(|existing| meow_mentions::mention_path_key(existing, platform) == key)
            {
                roots.push(root);
            }
        }
    }
    roots
}

const JOB_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
const JOB_EXIT_NOTE_CHARS: usize = 1_500;

struct TrackedJob {
    command: String,
    session_id: String,
    events: Option<Arc<EventHub>>,
    trace_id: Option<String>,
    side: bool,
    spool: Option<meow_session::SessionWriteSpool>,
    diagnostics: Option<DiagnosticsWriter>,
    observed: bool,
}

fn tracked_jobs() -> &'static std::sync::Mutex<std::collections::HashMap<String, TrackedJob>> {
    static TRACKED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, TrackedJob>>,
    > = std::sync::OnceLock::new();
    TRACKED.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn mark_job_observed(job_id: &str) {
    if let Some(job) = tracked_jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_mut(job_id)
    {
        job.observed = true;
    }
}

fn job_exit_tail(data: &str) -> String {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    let start = units.len().saturating_sub(JOB_EXIT_NOTE_CHARS);
    String::from_utf16_lossy(&units[start..])
}

/// 后台 job 退出且模型没通过 output/wait 看到：写入会话注记 + 广播 `job_exited`（↔ `notifyJobExit`）。
fn finish_tracked_job(job_id: &str, code: Option<i64>, tail: String) {
    let tracked = tracked_jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(job_id);
    let Some(tracked) = tracked else {
        return;
    };
    if tracked.observed {
        return;
    }
    let note = format!(
        "Background job {job_id} ({}) exited (code {}).{}",
        tracked.command,
        code.map(|code| code.to_string())
            .unwrap_or_else(|| "?".to_owned()),
        if tail.is_empty() {
            String::new()
        } else {
            format!("\nLast output:\n{tail}")
        }
    );
    if let Some(spool) = tracked.spool.as_ref() {
        spool.push(meow_session::SpooledWrite::ContextNote {
            content: note,
            source: "job".to_owned(),
        });
    }
    let event = MeowEvent::new(meow_events::EventPayload::JobExited(
        meow_events::JobExited {
            session_id: tracked.session_id.clone(),
            job_id: job_id.to_owned(),
            command: tracked.command.clone(),
            code: code.map(meow_events::JsNumber::from),
            tail: (!tail.is_empty()).then(|| tail.clone()),
        },
    ));
    if let Some(diagnostics) = tracked.diagnostics.as_ref() {
        diagnostics.on_event(&event);
    }
    let Some(events) = tracked.events.as_ref() else {
        return;
    };
    if let Ok(mut value) = serde_json::from_str::<Value>(&event.to_json_string()) {
        if let Some(object) = value.as_object_mut() {
            if let Some(trace_id) = tracked.trace_id.as_deref() {
                object.insert("traceId".to_owned(), Value::from(trace_id));
            }
            if tracked.side {
                object.insert("side".to_owned(), Value::Bool(true));
            }
        }
        events.publish(&value);
    }
}

/// 后台任务退出轮询（↔ `JobExitWatcher`）：200ms 看一次；消失 / 已观察静默收尾。
fn watch_job(manager: Arc<dyn meow_tool_exec::jobs::JobManager>, job_id: String) {
    let _ = std::thread::Builder::new()
        .name(format!("meow-job-{}", &job_id[..job_id.len().min(12)]))
        .spawn(move || {
            loop {
                std::thread::sleep(JOB_WATCH_INTERVAL);
                match manager.read(&job_id, None) {
                    None => {
                        tracked_jobs()
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&job_id);
                        break;
                    }
                    Some(chunk) if chunk.exited => {
                        let tail = job_exit_tail(&chunk.data);
                        finish_tracked_job(&job_id, chunk.code, tail);
                        break;
                    }
                    Some(_) => {}
                }
            }
        });
}

struct JobTrackingManager {
    inner: Arc<dyn meow_tool_exec::jobs::JobManager>,
    session_id: String,
    events: Option<Arc<EventHub>>,
    trace_id: Option<String>,
    side: bool,
    spool: Option<meow_session::SessionWriteSpool>,
    diagnostics: Option<DiagnosticsWriter>,
}

impl meow_tool_exec::jobs::JobManager for JobTrackingManager {
    fn start(
        &self,
        input: meow_tool_exec::jobs::StartJobInput,
    ) -> Result<meow_tool_exec::jobs::StartedJob, String> {
        let command = input.command.clone();
        let started = self.inner.start(input)?;
        tracked_jobs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                started.id.clone(),
                TrackedJob {
                    command,
                    session_id: self.session_id.clone(),
                    events: self.events.clone(),
                    trace_id: self.trace_id.clone(),
                    side: self.side,
                    spool: self.spool.clone(),
                    diagnostics: self.diagnostics.clone(),
                    observed: false,
                },
            );
        watch_job(Arc::clone(&self.inner), started.id.clone());
        Ok(started)
    }

    fn read(&self, id: &str, offset: Option<usize>) -> Option<meow_tool_exec::jobs::JobChunk> {
        let chunk = self.inner.read(id, offset);
        if chunk.as_ref().is_some_and(|chunk| chunk.exited) {
            mark_job_observed(id);
        }
        chunk
    }

    fn wait(
        &self,
        id: &str,
        options: meow_tool_exec::jobs::JobWaitOptions,
    ) -> Option<meow_tool_exec::jobs::JobChunk> {
        let chunk = self.inner.wait(id, options);
        if chunk.as_ref().is_some_and(|chunk| chunk.exited) {
            mark_job_observed(id);
        }
        chunk
    }

    fn write(&self, id: &str, data: &str) -> Result<(), String> {
        self.inner.write(id, data)
    }

    fn resize(&self, id: &str, cols: i64, rows: i64) -> Result<bool, String> {
        self.inner.resize(id, cols, rows)
    }

    fn has_resize(&self) -> bool {
        self.inner.has_resize()
    }

    fn kill(&self, id: &str) -> Result<(), String> {
        self.inner.kill(id)
    }

    fn list(&self) -> Vec<meow_tool_exec::jobs::JobInfo> {
        self.inner.list()
    }

    fn has_adopt(&self) -> bool {
        self.inner.has_adopt()
    }

    fn adopt(&self, input: meow_tool_exec::jobs::AdoptJobInput) -> Result<String, String> {
        self.inner.adopt(input)
    }
}

/// 工具执行器：只读工具走 [`ReadOnlyRunner`]，`run_command` 走 [`crate::tool_exec`]，
/// MCP 动态工具走 [`McpTools`]，其余走 [`WriteRunner`]。
///
/// `read-only` 模式在 runner 边界拦截写类工具——core 的门禁只覆盖 `ask` 模式，
/// 只读模式是宿主责任（Node 在 `executeToolCall` 里做同样的事）。MCP 工具按
/// `runtime.ts:9139-9142` 的口径**一律**拦（`mcpTool` 与 `requiresApproval` 并列），
/// 不只是 `trust: false` 的那些。
pub struct HostToolRunner {
    workspace: PathBuf,
    read: ReadOnlyRunner,
    write: WriteRunner,
    read_only: bool,
    /// 原始审批档（`ask` / `auto` / `read-only` / `full`）：`run_code` 的桥接与
    /// 越界写都要看它，光有 `read_only` 布尔不够。
    approval_mode: String,
    /// 会话模式（`chat` / `plan` / `goal`）：`run_code` 的计划模式守卫要看它。
    chat_mode: String,
    /// 根 runtime 的档位工具白名单（`task` / `admit` 始终放行）；`None` = 不裁剪。
    profile_tools: Option<Vec<String>>,
    /// 架构图主 Agent 工具白名单覆盖（`rootAgentTools`；`None` = 不覆盖）。
    harness_tools: Option<Vec<String>>,
    /// 拒绝文案里的档位标识（Node `not enabled for agent profile ...`）。
    profile_label: String,
    /// 当前模型可见的工具名（拒绝文案的 `Available now:`）。
    available_tools: Vec<String>,
    /// 审批事件出口：`run_code` 桥接审批要 emit `approval_required` / `approval_resolved`。
    events: Option<Arc<EventHub>>,
    trace_id: Option<String>,
    /// 会话 id：桥接审批事件的 `sessionId`。
    session_id: Option<String>,
    /// 子 Agent 来源 meta（后台/并行子 Agent 的 runner 单独装配时注入）。
    agent_meta: meow_events::AgentEventMeta,
    /// 子 Agent 独立中止信号（桥接审批等待同时响应它）。
    child_cancel: Option<meow_providers::net::CancelToken>,
    /// 侧栏会话标记：`job_exited` 等 runner 直发事件也要带 `side: true`。
    side: bool,
    /// 会话代写槽：后台 job 退出的上下文注记由 watcher 线程投递到这里落盘。
    write_spool: Option<meow_session::SessionWriteSpool>,
    /// 桥接审批的会话日志记录（`approval_requested` / `approval`）：runner 拿不到
    /// `SessionStore`，`meow-core` 在 `execute` 返回后按 [`ToolRunner::take_approval_records`]
    /// 收割落盘。
    approval_records: Arc<std::sync::Mutex<Vec<ApprovalLogRecord>>>,
    /// 宿主的诊断写入侧：桥接审批事件不经 `TurnHost::emit`，由这里补 `on_event`。
    diagnostics: Option<DiagnosticsWriter>,
    abort: AbortFlag,
    mcp: Option<Arc<McpTools>>,
    /// 「其余内置工具」（git / memory_* / session_search / update_plan / context_status）。
    /// 工作区、user 层记忆的 home、`full` 模式的越界开关都在构造时装好；不在这一批的
    /// `ask_user` / `diagnostics` / `web_*` 由它返回 `None`，继续落到 `Unknown tool`。
    misc: MiscTools,
    /// 媒体工具（read_video / show_video / read_file 的 PDF·图片分支）。
    /// 工作区与越界开关在构造时装好；vision / pdfDocuments 由调用方按 provider 模态注入。
    media: MediaTools,
    /// `job` 管理器：`run_command` 的 `background=true` 与 `job` 工具共用这一份
    /// （Node 的 desktop job-host；这里用 `meow-tool-exec` 的本地实现）。
    jobs: Option<Arc<dyn meow_tool_exec::jobs::JobManager>>,
    /// 插件创作三件套（plugin_authoring_guide / create_skill / create_plugin）。
    authoring: crate::tool_authoring::AuthoringTools,
    /// 跨回合 runtime 状态（写类工具成功后登记 `mutated_paths`，供下一轮 @ 注入失效占位）。
    runtime: Option<SharedRuntime>,
    /// 回合层统一审批门禁已放行的调用 id（动态工具执行时不再重复弹窗）。
    approved_calls: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl HostToolRunner {
    /// 会话模式（`chat` / `plan` / `goal`）：由回合入口按会话的 `session_settings.mode` 传入。
    pub fn with_chat_mode(mut self, chat_mode: &str) -> Self {
        self.chat_mode = chat_mode.to_owned();
        self
    }

    /// 根 runtime 的档位工具白名单 + 当前可用工具名：执行面也按 Node `toolAllowed`
    /// 拒绝档位不允许的调用（模型从旧历史里仍可能点出被裁掉的工具）。
    pub fn with_profile_tools(
        mut self,
        profile_tools: Option<Vec<String>>,
        profile_label: impl Into<String>,
        available_tools: Vec<String>,
    ) -> Self {
        self.profile_tools = profile_tools;
        self.profile_label = profile_label.into();
        self.available_tools = available_tools;
        self
    }

    /// 架构图 `rootAgentTools` 执行面白名单（Node `toolAllowed` 的 harnessTools 分支）。
    pub fn with_harness_tools(mut self, harness_tools: Option<Vec<String>>) -> Self {
        self.harness_tools = harness_tools;
        self
    }

    /// web 工具按本回合会话 provider 装配（Node `webToolsForTurn` 读 `this.activeProvider()`，
    /// 不能一律用进程级激活项；`original_question` 给 `sendOriginalQuestion` 用）。
    pub fn with_web_provider(mut self, provider: &Value, original_question: Option<&str>) -> Self {
        self.misc = self.misc.clone().with_web(
            crate::web_tools::search_fn_for(provider, original_question),
            crate::web_tools::fetch_fn_for(provider),
        );
        self
    }

    /// 审批事件出口（宿主的事件 hub + traceId）：`run_code` 的桥接审批靠它把审批框送到界面。
    pub fn with_event_channel(mut self, events: Arc<EventHub>, trace_id: Option<String>) -> Self {
        self.events = Some(events);
        self.trace_id = trace_id;
        self
    }

    /// 会话 id：桥接审批事件的 `sessionId`。
    pub fn with_session_id(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_owned());
        self
    }

    pub fn with_agent_meta(mut self, meta: meow_events::AgentEventMeta) -> Self {
        self.agent_meta = meta;
        self
    }

    pub fn with_child_cancel(mut self, cancel: Option<meow_providers::net::CancelToken>) -> Self {
        self.child_cancel = cancel;
        self
    }

    pub fn new(workspace: impl AsRef<Path>, approval_mode: &str, abort: AbortFlag) -> Self {
        let workspace = workspace.as_ref().to_path_buf();
        let allow_outside_workspace = approval_mode == "full";
        let mut read = ReadOnlyRunner::new(workspace.clone()).with_read_coverage();
        read.allow_outside_workspace = allow_outside_workspace;
        let mut write = WriteRunner::new(workspace.clone());
        write.allow_outside_workspace = allow_outside_workspace;
        // user 层记忆的 home 与会话 config 同源（`MEOWCODE_HOME_DIR || os.homedir()`）；
        // 会话目录先按 `workspace/../sessions` 推断，生产路径见 `with_session_search`。
        // `web_search` / `web_fetch` 的后端：两条独立分支（Node 的 `webToolsForTurn`）——
        // 只有「当前 provider 有原生搜索」才注入 search，而 fetch 只要配置了 provider 就有。
        // 合成一个 `if let (Some, Some)` 会让没有原生搜索的模型看到 `web_fetch` 却执行不了。
        let misc = MiscTools::new(
            &workspace,
            crate::tool_misc::default_home_dir(),
            allow_outside_workspace,
        )
        .with_web(crate::web_tools::search_fn(), crate::web_tools::fetch_fn());
        // 媒体分支与只读 runner 共用同一套路径守卫：越界开关必须一致，
        // 否则同一个 read_file 在两条通道上会给出不同的越界结论。
        let media = MediaTools::new(&workspace, allow_outside_workspace)
            .with_pdf_loader(Box::new(crate::pdf_engine::NativePdfLoader))
            .with_shrink_image(Box::new(meow_tool_media::NativeShrinker));
        let authoring = crate::tool_authoring::AuthoringTools::new(
            workspace.clone(),
            crate::tool_misc::default_home_dir(),
        );
        Self {
            workspace: workspace.clone(),
            read,
            write,
            read_only: approval_mode == "read-only",
            approval_mode: approval_mode.to_owned(),
            chat_mode: "chat".to_owned(),
            profile_tools: None,
            harness_tools: None,
            profile_label: String::new(),
            available_tools: Vec::new(),
            events: None,
            trace_id: None,
            session_id: None,
            agent_meta: meow_events::AgentEventMeta::default(),
            child_cancel: None,
            side: false,
            write_spool: None,
            approval_records: Arc::new(std::sync::Mutex::new(Vec::new())),
            diagnostics: None,
            abort,
            misc,
            media,
            mcp: None,
            jobs: Some(meow_tool_exec::jobs::shared_local_job_manager(&workspace)),
            authoring,
            runtime: None,
            approved_calls: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// 会话代写槽：后台 job 退出注记由 watcher 线程投递到会话写者。
    pub fn with_write_spool(mut self, spool: Option<meow_session::SessionWriteSpool>) -> Self {
        self.write_spool = spool;
        self
    }

    /// 包一层按会话登记的 job 管理器：记录所属会话、观察 read/wait 退出、退出后发事件 + 注记。
    fn tracked_jobs(&self) -> Option<Arc<dyn meow_tool_exec::jobs::JobManager>> {
        let jobs = self.jobs.as_ref()?;
        let Some(session_id) = self.session_id.clone() else {
            return Some(Arc::clone(jobs));
        };
        Some(Arc::new(JobTrackingManager {
            inner: Arc::clone(jobs),
            session_id,
            events: self.events.clone(),
            trace_id: self.trace_id.clone(),
            side: self.side,
            spool: self.write_spool.clone(),
            diagnostics: self.diagnostics.clone(),
        }))
    }

    /// 换掉 `job` 管理器；`None` = 本环境没有后台任务（`background` 回 Node 那句原文）。
    pub fn with_jobs(mut self, jobs: Option<Arc<dyn meow_tool_exec::jobs::JobManager>>) -> Self {
        self.jobs = jobs;
        self
    }

    /// 桌面 job-host 在场（`MEOWCODE_JOB_HOST`）时把后台任务交给它的终端 PTY：
    /// 用户能在终端页签里接管输入；不在场时保持本地子进程管理器。
    pub fn with_remote_jobs_if_configured(mut self) -> Self {
        if let Some(jobs) = crate::jobs_remote::shared_manager_from_env() {
            self.jobs = Some(jobs);
        }
        self
    }

    /// 接上 `context_status action=compact` 的请求位。
    pub fn with_context_compaction_request(
        mut self,
        flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.misc = self.misc.clone().with_context_compaction_request(flag);
        self
    }

    /// 接上实时上下文用量：`context_status` 每次调用读取回合循环写入的最新值。
    pub fn with_context_usage_cell(mut self, cell: ContextUsageCell) -> Self {
        let source: Arc<dyn Fn() -> Option<meow_tool_misc::misc::ContextUsage> + Send + Sync> =
            Arc::new(move || {
                cell.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            });
        self.misc = self.misc.clone().with_context_usage_source(source);
        self
    }

    /// 接上会话检索：会话目录（`MEOWCODE_SESSIONS_DIR`）与要排除的当前会话
    /// （Node 的 `sessionSearchScope`，`runtime.ts:6177`）。
    pub fn with_session_search(
        mut self,
        sessions_dir: impl Into<PathBuf>,
        exclude_session_id: Option<String>,
    ) -> Self {
        self.misc = self
            .misc
            .with_session_search(sessions_dir, exclude_session_id);
        self
    }

    /// 接上 MCP 路由（[`ServerTurnHost::runner`] 已自动接）。
    pub fn with_mcp(mut self, mcp: Arc<McpTools>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    /// 换掉媒体执行器：`HostToolRunner::new` 里的缺省实现 vision / pdfDocuments 都是 false，
    /// 调用方知道 provider 模态时用这条覆盖。
    pub fn with_media(mut self, media: MediaTools) -> Self {
        self.media = media;
        self
    }

    /// 当前模型是否接受图片工具结果（`provider.inputModalities` 含 `image`）：
    /// 同步到媒体分支的图片附件通道与只读 runner 的 `read_file`。
    pub fn with_vision(mut self, vision: bool) -> Self {
        self.read.vision = vision;
        self.media = self.media.with_vision(vision);
        self
    }

    /// 模型是否接受 PDF 文档块（`inputModalities` 含 `pdf` 且协议支持）。
    pub fn with_pdf_documents(mut self, pdf_documents: bool) -> Self {
        self.media = self.media.with_pdf_documents(pdf_documents);
        self
    }

    /// 用户显式附加的文件 / 文件夹：只读工具与媒体工具都可直接打开，工作区外也免审批。
    pub fn with_extra_read_roots(mut self, roots: Vec<String>) -> Self {
        self.read.extra_read_roots = roots.clone();
        self.media = self.media.with_extra_read_roots(roots);
        self
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// 宿主注册的动态工具（已安装插件 / `create_plugin` 产出的工具）。
    ///
    /// 语义对齐 Node `executeTool`：动态工具先于内置分发；`requiresApproval` 的调用
    /// 在非 `full` 档逐调用问用户（与 `run_code` 同一个 broker、同一组事件与日志），
    /// 只读会话里这类调用直接拒绝。宿主离线 / 工具未注册 → `None`，交给本地分发。
    fn plugin_dynamic(
        &self,
        call: &ToolCallInput,
        child_scope: Option<&meow_core::tools::ChildToolScope>,
    ) -> Option<ToolOutcome> {
        let requires_approval = crate::node_peer::dynamic_tool_approval(&call.name)?;
        // 统一审批门禁（core）已经为这次调用放行：不再重复弹窗。
        let approved_by_gate = self
            .approved_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&call.id);
        if self.read_only && requires_approval {
            return Some(ToolOutcome::text(
                format!(
                    "Tool {} blocked: the session is in read-only mode.",
                    call.name
                ),
                false,
            ));
        }
        let allow_outside = self.approval_mode == "full";
        let input_value: Value = serde_json::from_str(&call.arguments)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        let remembered = meow_core::approval::try_remembered_rule(
            &self.workspace,
            &call.name,
            &input_value,
            None,
            false,
        )
        .is_some();
        if requires_approval && !allow_outside && !remembered && !approved_by_gate {
            let (Some(events), Some(session_id)) = (self.events.clone(), self.session_id.clone())
            else {
                return Some(ToolOutcome::text(
                    format!(
                        "Tool {} blocked: approval is required but no approval channel is available.",
                        call.name
                    ),
                    false,
                ));
            };
            let session_id = child_scope
                .map(|scope| scope.session_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or(session_id);
            let bridge_meta = child_scope
                .map(|scope| scope.meta.clone())
                .unwrap_or_else(|| self.agent_meta.clone());
            let bridge_cancel = child_scope
                .and_then(|scope| scope.cancel.clone())
                .or_else(|| self.child_cancel.clone());
            let decider_cancel = bridge_cancel.clone();
            let abort = self.abort.clone();
            let trace_id = self.trace_id.clone();
            let diagnostics = self.diagnostics.clone();
            let side = self.side;
            let channel = crate::tool_exec::BridgeApproval {
                session_id: session_id.clone(),
                parent_call_id: call.id.clone(),
                meta: bridge_meta.clone(),
                decider: Arc::new(move |request| {
                    let mut policy = crate::approvals::InteractiveApproval::new(
                        crate::approvals::shared(),
                        abort.clone(),
                    )
                    .with_cancel(decider_cancel.clone());
                    policy.decide(request)
                }),
                emitter: Arc::new(move |value: &Value| {
                    let mut value = value.clone();
                    if let Some(object) = value.as_object_mut() {
                        if let Some(trace_id) = trace_id.as_deref() {
                            object.insert("traceId".to_owned(), Value::from(trace_id));
                        }
                        if side {
                            object.insert("side".to_owned(), Value::Bool(true));
                        }
                    }
                    events.publish(&value);
                }),
                records: Some(Arc::clone(&self.approval_records)),
                diagnostics,
            };
            let input_value: Value = serde_json::from_str(&call.arguments)
                .unwrap_or_else(|_| Value::Object(Default::default()));
            let request = meow_core::approval::ApprovalRequest {
                call_id: call.id.clone(),
                session_id,
                workspace: Some(self.workspace.to_string_lossy().into_owned()),
                parent_session_id: bridge_meta.parent_session_id.clone(),
                agent_id: bridge_meta.agent_id.clone(),
                agent_description: bridge_meta.agent_description.clone(),
                tool: call.name.clone(),
                input: input_value.clone(),
                diff: None,
                risk: None,
                stale: false,
                hook_reason: None,
                sandbox_escape: None,
            };
            let input_for_rule = input_value.clone();
            crate::tool_exec::push_approval_record(
                &channel,
                ApprovalLogRecord::Requested {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    input: input_value.clone(),
                    diff: None,
                    risk: None,
                },
            );
            crate::tool_exec::emit_event(
                &channel,
                &meow_core::approval::approval_required_event(&request, None),
            );
            // PermissionRequest hook 与人工审批并行：allow/deny 立即结算，ask 等同没决定。
            let mut decision = meow_core::approval::ApprovalDecision::Approved;
            let mut by_hook = false;
            let mut hook_denied_label: Option<String> = None;
            if crate::node_peer::has_hook("permission_request")
                && let Some(hook) = crate::node_peer::run_hook(
                    "permission_request",
                    serde_json::json!({
                        "hook": "permission_request",
                        "sessionId": &channel.session_id,
                        "callId": call.id,
                        "tool": call.name,
                        "input": input_value,
                    }),
                    None,
                )
            {
                match hook.get("permission").and_then(Value::as_str) {
                    Some("allow") => {
                        decision = meow_core::approval::ApprovalDecision::Approved;
                        by_hook = true;
                    }
                    Some("deny") => {
                        let reason = hook
                            .get("reason")
                            .and_then(Value::as_str)
                            .filter(|reason| !reason.is_empty());
                        hook_denied_label = Some(
                            reason
                                .unwrap_or("denied by PermissionRequest hook")
                                .to_owned(),
                        );
                        decision = meow_core::approval::ApprovalDecision::Denied { feedback: None };
                        by_hook = true;
                    }
                    _ => {}
                }
            }
            if !by_hook {
                decision = (channel.decider)(&request);
            }
            crate::tool_exec::emit_event(
                &channel,
                &meow_core::approval::approval_resolved_event_by(
                    &channel.session_id,
                    &call.id,
                    &decision,
                    if by_hook {
                        meow_events::ApprovalBy::Hook
                    } else if !decision.is_approved()
                        && (self.abort.is_aborted()
                            || bridge_cancel
                                .as_ref()
                                .is_some_and(meow_providers::net::CancelToken::is_cancelled))
                    {
                        meow_events::ApprovalBy::Abort
                    } else {
                        meow_events::ApprovalBy::User
                    },
                ),
            );
            if decision.is_approved()
                && !by_hook
                && let Some(scope) = decision.remember_scope()
            {
                let _ = meow_core::approval::remember_approval(
                    &self.workspace,
                    &call.name,
                    &input_for_rule,
                    scope,
                    &[],
                    &[],
                );
            }
            crate::tool_exec::push_approval_record(
                &channel,
                ApprovalLogRecord::Resolved {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    input: input_value,
                    approved: decision.is_approved(),
                    reason: if by_hook {
                        Some("permission_request_hook".to_owned())
                    } else if !decision.is_approved()
                        && (self.abort.is_aborted()
                            || bridge_cancel
                                .as_ref()
                                .is_some_and(meow_providers::net::CancelToken::is_cancelled))
                    {
                        Some("aborted".to_owned())
                    } else {
                        None
                    },
                },
            );
            if !decision.is_approved() {
                let output = match hook_denied_label {
                    Some(label) => format!(
                        "Permission denied by hook: {label}.{}",
                        meow_core::approval::DENIAL_GUIDANCE
                    ),
                    None => crate::tool_exec::denial_output(&decision),
                };
                return Some(ToolOutcome::text(output, false));
            }
        }
        let workspace = self.workspace.to_string_lossy().into_owned();
        match crate::node_peer::execute_dynamic_tool(
            &call.name,
            &call.arguments,
            &workspace,
            allow_outside,
            false,
        ) {
            Some(Ok(result)) => Some(ToolOutcome {
                ok: result.get("ok").and_then(Value::as_bool).unwrap_or(true),
                output: result
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                images: result
                    .get("images")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                documents: result
                    .get("documents")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                videos: result
                    .get("videos")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                sandbox_denial: None,
            }),
            Some(Err(message)) => Some(ToolOutcome::text(message, false)),
            // 已经按注册工具处理（审批也可能已发出）：宿主中途掉线必须明确报错，
            // 不能落回本地分发回 `Unknown tool`（那会让模型与用户误以为工具不存在）
            None => Some(ToolOutcome::text(
                format!(
                    "Tool {} failed: the plugin host became unavailable.",
                    call.name
                ),
                false,
            )),
        }
    }
}

impl ToolRunner for HostToolRunner {
    fn is_parallel_safe(&self, name: &str) -> bool {
        meow_core::tools::READ_ONLY_PARALLEL_TOOLS.contains(&name)
            || self
                .mcp
                .as_ref()
                .is_some_and(|mcp| mcp.is_parallel_safe(name))
    }

    fn execute(&self, call: &ToolCallInput) -> ToolOutcome {
        self.execute_guarded(call, true, false, None)
    }

    fn execute_child(&self, call: &ToolCallInput, deny_host_writes: bool) -> ToolOutcome {
        self.execute_guarded(call, false, deny_host_writes, None)
    }

    fn execute_child_with_scope(
        &self,
        call: &ToolCallInput,
        scope: &meow_core::tools::ChildToolScope,
    ) -> ToolOutcome {
        self.execute_guarded(call, false, scope.deny_host_writes, Some(scope))
    }

    fn execute_sandbox_override(&self, call: &ToolCallInput, bypass: bool) -> ToolOutcome {
        self.sandbox_override_guarded(call, bypass, true, false)
    }

    fn execute_sandbox_override_child(
        &self,
        call: &ToolCallInput,
        bypass: bool,
        deny_host_writes: bool,
    ) -> ToolOutcome {
        self.sandbox_override_guarded(call, bypass, false, deny_host_writes)
    }

    fn should_abort(&self) -> bool {
        self.abort.is_aborted()
            || self
                .child_cancel
                .as_ref()
                .is_some_and(meow_providers::net::CancelToken::is_cancelled)
    }

    fn take_approval_records(&self) -> Vec<ApprovalLogRecord> {
        let mut records = self
            .approval_records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *records)
    }

    fn mark_approved(&self, call_id: &str) {
        self.approved_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(call_id.to_owned());
    }
}

impl HostToolRunner {
    fn execute_guarded(
        &self,
        call: &ToolCallInput,
        enforce_root_guards: bool,
        deny_host_writes: bool,
        child_scope: Option<&meow_core::tools::ChildToolScope>,
    ) -> ToolOutcome {
        let input: Value =
            serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({}));
        // 插件 `tool_call` / `tool_result` hooks 由回合层执行（先于审批门禁，且覆盖
        // `task` / `update_plan` / `ask_user` / `admit`）；这里只保留执行后的宿主副作用。
        let outcome = self.execute_inner(call, enforce_root_guards, deny_host_writes, child_scope);
        let effective_input: Value =
            serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({}));
        // `noteMutatedPath`：写成功就登记，下一轮 @ 同一文件不能再用「已读」占位
        // （历史里的内容已经是旧的）。只记工作区内的 write_file / edit_file / multi_edit。
        if outcome.ok
            && matches!(
                call.name.as_str(),
                "write_file" | "edit_file" | "multi_edit"
            )
            && let (Some(runtime), Some(args)) = (&self.runtime, input.as_object())
        {
            let paths = crate::tool_exec::writable_paths(&call.name, args);
            if !paths.is_empty() {
                let mut state = runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for raw in paths {
                    if let Ok(absolute) =
                        meow_tool_read::paths::resolve_within_workspace(&self.workspace, &raw)
                    {
                        state
                            .mutated_paths
                            .insert(crate::file_mentions::path_key(&absolute.to_string_lossy()));
                    }
                }
            }
        }
        // Node `executeToolCall`：git 写操作成功后发 `git_changed`，让 git 面板/胶囊立即刷新。
        if outcome.ok
            && call.name == "git"
            && meow_tool_misc::git::is_mutating_git_action(&effective_input)
        {
            self.emit_git_changed();
        }
        // 审批标记只对本次执行有效；非动态分支没消费的也要清掉（防止长生命周期 runner 堆积）。
        self.approved_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&call.id);
        outcome
    }

    fn emit_git_changed(&self) {
        let (Some(events), Some(session_id)) = (self.events.as_ref(), self.session_id.as_ref())
        else {
            return;
        };
        let event = meow_events::MeowEvent::new(meow_events::EventPayload::GitChanged(
            meow_events::GitChanged {
                session_id: Some(session_id.clone()),
            },
        ));
        if let Some(diagnostics) = self.diagnostics.as_ref() {
            diagnostics.on_event(&event);
        }
        if let Ok(mut value) = serde_json::from_str::<Value>(&event.to_json_string()) {
            if let Some(object) = value.as_object_mut() {
                if let Some(trace_id) = self.trace_id.as_deref() {
                    object.insert("traceId".to_owned(), Value::from(trace_id));
                }
                if self.side {
                    object.insert("side".to_owned(), Value::Bool(true));
                }
            }
            events.publish(&value);
        }
    }

    fn sandbox_override_guarded(
        &self,
        call: &ToolCallInput,
        bypass: bool,
        enforce_root_guards: bool,
        deny_host_writes: bool,
    ) -> ToolOutcome {
        if call.name == "run_command" && !self.read_only {
            let tracked = self.tracked_jobs();
            crate::tool_exec::run_command_tool_with(
                &self.workspace,
                call,
                self.abort.handle(),
                tracked.as_ref(),
                bypass,
            )
        } else {
            self.execute_inner(call, enforce_root_guards, deny_host_writes, None)
        }
    }

    fn execute_inner(
        &self,
        call: &ToolCallInput,
        enforce_root_guards: bool,
        deny_host_writes: bool,
        child_scope: Option<&meow_core::tools::ChildToolScope>,
    ) -> ToolOutcome {
        let input: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        let empty = serde_json::Map::new();
        let plan_args = input.as_object().unwrap_or(&empty);
        let harness_allows = self.harness_tools.as_deref().is_none_or(|tools| {
            call.name == "task"
                || call.name == "admit"
                || tools.iter().any(|tool| tool == &call.name)
        });
        if enforce_root_guards
            && (!harness_allows
                || !crate::task_runtime::profile_allows_name(
                    self.profile_tools.as_deref(),
                    &call.name,
                ))
        {
            let available =
                (!self.available_tools.is_empty()).then_some(self.available_tools.as_slice());
            return ToolOutcome::text(
                meow_tool_misc::misc::format_tool_rejection(
                    &call.name,
                    meow_tool_misc::misc::RejectionKind::Unavailable,
                    &format!("not enabled for agent profile \"{}\"", self.profile_label),
                    None,
                    available,
                    None,
                ),
                false,
            );
        }
        let plan_paths =
            if self.chat_mode == "plan" && crate::tool_exec::is_writable_root_tool(&call.name) {
                crate::tool_exec::within_plans_dir(&self.workspace, &call.name, plan_args)
            } else {
                None
            };
        // 计划模式：只放行 plans/ 下的计划文档写入；命令、写类工具、子 Agent、MCP 等一律拒绝。
        if self.chat_mode == "plan" && plan_paths.is_none() {
            let dynamic_needs_approval =
                crate::node_peer::dynamic_tool_approval(&call.name) == Some(true);
            let git_mutating =
                call.name == "git" && meow_tool_misc::git::is_mutating_git_action(&input);
            if call.name == "task"
                || requires_approval(&call.name)
                || crate::tool_authoring::requires_approval(&call.name)
                || is_mcp_tool_name(&call.name)
                || dynamic_needs_approval
                || git_mutating
            {
                return ToolOutcome::text(crate::tool_exec::plan_mode_rejection(&call.name), false);
            }
        }
        if self.read_only
            && plan_paths.is_none()
            && (requires_approval(&call.name)
                || crate::tool_authoring::requires_approval(&call.name)
                || is_mcp_tool_name(&call.name))
        {
            return ToolOutcome::text(
                format!(
                    "Tool {} blocked: the session is in read-only mode.",
                    call.name
                ),
                false,
            );
        }
        // 媒体分支必须在文本读取之前：read_file 的 PDF 走文本层、图片按 vision 附件，
        // 落到 meow-tool-read 的行切片器会被当二进制拒绝 / 读成乱码。
        // read_video / show_video 恒有结果（含入参校验失败）；read_file 回 None 表示
        // 「不是媒体」，继续走下面的 READ_TOOLS。
        if matches!(
            call.name.as_str(),
            "read_file" | "read_video" | "show_video"
        ) && let Some(outcome) = self.media.execute(call)
        {
            return outcome;
        }
        let tracked_jobs = self.tracked_jobs();
        let outcome = if READ_TOOLS.contains(&call.name.as_str()) {
            self.read.execute(call)
        } else if call.name == "run_command" {
            crate::tool_exec::run_command_tool(
                &self.workspace,
                call,
                self.abort.handle(),
                tracked_jobs.as_ref(),
            )
        } else if call.name == "job" {
            crate::tool_exec::run_job_tool(tracked_jobs.as_ref(), call, &|| self.abort.is_aborted())
        } else if call.name == "run_code" {
            // 沙箱子集：读走沙箱内实现，写/命令按审批档决定是否桥到宿主；
            // 有事件出口 + 会话 id 时逐调用走审批（`ask` 档也桥接）。
            let approval = match (self.events.clone(), self.session_id.clone()) {
                (Some(events), Some(session_id)) => {
                    let session_id = child_scope
                        .map(|scope| scope.session_id.clone())
                        .filter(|id| !id.is_empty())
                        .unwrap_or(session_id);
                    let bridge_meta = child_scope
                        .map(|scope| scope.meta.clone())
                        .unwrap_or_else(|| self.agent_meta.clone());
                    let bridge_cancel = child_scope
                        .and_then(|scope| scope.cancel.clone())
                        .or_else(|| self.child_cancel.clone());
                    let abort = self.abort.clone();
                    let trace_id = self.trace_id.clone();
                    let diagnostics = self.diagnostics.clone();
                    let side = self.side;
                    Some(crate::tool_exec::BridgeApproval {
                        session_id,
                        parent_call_id: call.id.clone(),
                        meta: bridge_meta,
                        decider: Arc::new(move |request| {
                            let mut policy = crate::approvals::InteractiveApproval::new(
                                crate::approvals::shared(),
                                abort.clone(),
                            )
                            .with_cancel(bridge_cancel.clone());
                            policy.decide(request)
                        }),
                        emitter: Arc::new(move |value: &Value| {
                            let mut value = value.clone();
                            if let Some(object) = value.as_object_mut() {
                                if let Some(trace_id) = trace_id.as_deref() {
                                    object.insert("traceId".to_owned(), Value::from(trace_id));
                                }
                                if side {
                                    object.insert("side".to_owned(), Value::Bool(true));
                                }
                            }
                            events.publish(&value);
                        }),
                        records: Some(Arc::clone(&self.approval_records)),
                        diagnostics,
                    })
                }
                _ => None,
            };
            crate::tool_exec::run_code_tool_with_approval_policy(
                &self.workspace,
                call,
                self.abort.handle(),
                tracked_jobs.as_ref(),
                &self.approval_mode,
                &self.chat_mode,
                approval.as_ref(),
                deny_host_writes,
            )
        } else if let Some(outcome) = self.authoring.execute(call) {
            // 插件三件套（写盘/读速查），普通会话与只读会话都可见（只读门禁在上面）
            outcome
        } else if let Some(outcome) = self.misc.execute(call) {
            // 本批工具在上面都没命中（名字互不重叠），交给 `meow-tool-misc` 的分发器；
            // `None` 表示不归这一批（ask_user / diagnostics / web_* / 未接的 session_search）。
            outcome
        } else if let Some(mcp) = &self.mcp {
            if mcp.handles(&call.name) {
                mcp.execute(call, &self.workspace)
            } else if let Some(outcome) = self.plugin_dynamic(call, child_scope) {
                outcome
            } else {
                self.write.execute(call)
            }
        } else if let Some(outcome) = self.plugin_dynamic(call, child_scope) {
            outcome
        } else {
            self.write.execute(call)
        };
        if outcome.ok
            && let Some(path) = plan_paths.as_ref().and_then(|paths| paths.first())
        {
            self.emit_plan_documented(path);
        }
        outcome
    }

    /// 计划文档落盘成功：广播 `plan_documented`（↔ `runtime.ts:9281`）。
    fn emit_plan_documented(&self, path: &Path) {
        let (Some(events), Some(session_id)) = (self.events.as_ref(), self.session_id.as_ref())
        else {
            return;
        };
        let event = meow_events::MeowEvent::new(meow_events::EventPayload::PlanDocumented(
            meow_events::PlanDocumented {
                session_id: session_id.clone(),
                path: meow_tool_read::paths::display_path(&self.workspace, path),
            },
        ));
        if let Some(diagnostics) = self.diagnostics.as_ref() {
            diagnostics.on_event(&event);
        }
        if let Ok(mut value) = serde_json::from_str::<Value>(&event.to_json_string()) {
            if let (Some(trace_id), Some(object)) =
                (self.trace_id.as_deref(), value.as_object_mut())
            {
                object.insert("traceId".to_owned(), Value::from(trace_id));
            }
            events.publish(&value);
        }
    }
}

/// 一条会话的回合入口：复用同一个 [`SessionStore`]，每个回合开一个 [`SessionLog`]。
///
/// `SessionStore` 是 `!Send` 的（见模块文档缺口 3），所以这个包装只能在持有它的线程上跑；
/// 一条会话的多个回合天然串行（`&mut self`）。
pub struct HostSession {
    store: SessionStore,
}

impl HostSession {
    pub fn create(path: impl AsRef<Path>, cwd: &str) -> Result<Self, SessionError> {
        SessionStore::create(path, cwd, &CreateOptions::default()).map(|store| Self { store })
    }

    pub fn create_with(
        path: impl AsRef<Path>,
        cwd: &str,
        options: &CreateOptions,
        env: StoreEnv,
    ) -> Result<Self, SessionError> {
        SessionStore::create_with(path, cwd, options, env).map(|store| Self { store })
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        SessionStore::load(path).map(|store| Self { store })
    }

    pub fn load_with(path: impl AsRef<Path>, env: StoreEnv) -> Result<Self, SessionError> {
        SessionStore::load_with(path, env).map(|store| Self { store })
    }

    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut SessionStore {
        &mut self.store
    }

    pub fn id(&self) -> Result<String, SessionError> {
        self.store.id()
    }

    pub fn close(&mut self) -> Result<(), SessionError> {
        self.store.close()
    }

    /// 跑一个回合。事件、审批、工具、落盘全部通过注入的 [`TurnHost`] 与 `runner`。
    ///
    /// 回合起止（`trace.ts` 的 turn span）与提示词轨迹的静态输入（`TurnPlan`）在这里
    /// 交给 [`DiagnosticsWriter`]；每个请求 / 工具事件的增量更新在 [`TurnHost::emit`] 与
    /// [`TurnHost::client`] 里。`traceId` 与 Node 的 `session.traceId` 同口径：
    /// 宿主显式注入的优先，其次会话头的 `traceId`，最后回落到会话 id。
    pub async fn run_turn(
        &mut self,
        host: &mut ServerTurnHost,
        runner: &dyn ToolRunner,
        plan: &TurnPlan,
    ) -> TurnOutcome {
        let session_id = self.store.id().unwrap_or_default();
        let trace_id = host.trace_id.clone().unwrap_or_else(|| {
            self.store
                .entries()
                .first()
                .and_then(|header| header.get("traceId"))
                .and_then(|value| value.as_string())
                .and_then(|text| text.to_utf8())
                .unwrap_or_else(|| session_id.clone())
        });
        host.diagnostics.begin_turn(TurnTraceInput {
            session_id: &session_id,
            trace_id: &trace_id,
            turn_id: &plan.turn_id,
            provider: &plan.provider,
            messages: &plan.messages,
            tools: &plan.tools,
            approval_mode: &plan.approval_mode,
        });
        let mut log = SessionLog::new(&mut self.store);
        let outcome = meow_core::turn::run_turn(host, &mut log, runner, plan).await;
        host.diagnostics.end_turn(
            outcome.status,
            outcome.error.as_deref(),
            host.abort.is_aborted(),
        );
        outcome
    }
}

/// 后台子 Agent 的线程入口：自建宿主跑独立子回合，完成后把结算交回父会话线程。
fn run_background_child(
    events: Arc<EventHub>,
    context: BackgroundContext,
    request: meow_core::turn::BackgroundSubagentRequest,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            finish_background_failure(
                &events,
                &context,
                &request,
                format!("background subagent runtime is unavailable: {error}"),
            );
            return;
        }
    };
    runtime.block_on(async move {
        let mut store = match meow_session::SessionStore::load(&request.child_path) {
            Ok(store) => store,
            Err(error) => {
                finish_background_failure(&events, &context, &request, error.to_string());
                return;
            }
        };
        let mut task_runtime = crate::task_runtime::production(
            &store,
            std::path::Path::new(&request.task_config.sessions_dir),
            request.role.provider.clone(),
        );
        task_runtime.config = request.task_config.clone();
        let abort = AbortFlag::new();
        let policy =
            crate::approvals::InteractiveApproval::new(context.approvals.clone(), abort.clone());
        let cell: ContextUsageCell = Arc::new(std::sync::Mutex::new(None));
        let manual_compaction = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let workspace = request
            .workspace
            .as_deref()
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        let mut inner = match ServerTurnHost::new(events.clone()) {
            Ok(host) => host
                .with_abort(abort)
                .with_approval(Box::new(policy))
                .with_runtime(context.runtime_state.clone())
                .with_chat_mode("chat")
                .with_approval_mode(&request.role.approval_mode)
                .with_workspace(&workspace)
                .with_task_runtime(task_runtime)
                .with_session_id(&request.agent_id)
                .with_context_usage_cell(cell.clone())
                .with_manual_compaction_cell(manual_compaction.clone())
                .with_trace_id(request.trace_id.clone()),
            Err(error) => {
                finish_background_failure(&events, &context, &request, error.to_string());
                return;
            }
        };
        let read_roots =
            crate::turn_host::attachment_read_roots(&request.initial_messages, &request.prompt);
        let meta = meow_events::AgentEventMeta {
            agent_id: Some(request.agent_id.clone()),
            parent_session_id: Some(request.parent_session_id.clone()),
            agent_description: Some(request.description.clone()),
        };
        let cancel = child_token(&request.agent_id);
        let mut runner = inner
            .runner(&workspace, &request.role.approval_mode)
            .with_web_provider(&request.role.provider, Some(&request.prompt))
            .with_session_id(&request.agent_id)
            .with_agent_meta(meta.clone())
            .with_child_cancel(cancel.clone())
            .with_vision(crate::provider_registry::accepts_images(Some(
                &request.role.provider,
            )))
            .with_pdf_documents(crate::provider_registry::accepts_pdf(Some(
                &request.role.provider,
            )))
            .with_extra_read_roots(read_roots)
            .with_context_usage_cell(cell)
            .with_context_compaction_request(manual_compaction)
            .with_remote_jobs_if_configured();
        if let Ok(sessions_dir) = std::env::var("MEOWCODE_SESSIONS_DIR") {
            if !sessions_dir.trim().is_empty() {
                runner = runner
                    .with_session_search(sessions_dir, Some(request.parent_session_id.clone()));
            }
        }
        let steer = child_steer_receiver(&request.agent_id);
        let mut child_host = meow_core::turn::SubagentHost::for_child(
            &mut inner,
            meta,
            Some(request.task_config.clone()),
            cancel,
            steer,
        )
        .with_agent_type(request.agent_type.clone());
        let turn_id = meow_session::IdSource::next_uuid(&mut meow_session::RandomIds::default());
        // 子 runtime 的插件 hooks（与 Node `createSubagentRuntime` 的 plugins + hookScope 同口径）。
        let mut prompt = request.prompt.clone();
        if let Some(hook) = child_host.run_hook(
            "prompt_submit",
            serde_json::json!({
                "hook": "prompt_submit",
                "sessionId": request.agent_id,
                "text": prompt,
            }),
        ) {
            if let Some(rewritten) = hook.get("text").and_then(Value::as_str) {
                prompt = rewritten.to_owned();
            }
            if hook.get("block").and_then(Value::as_bool) == Some(true) {
                let reason = hook
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(|reason| format!("Prompt blocked by plugin: {reason}"))
                    .unwrap_or_else(|| "Prompt blocked by plugin.".to_owned());
                drop(child_host);
                child_forget(&request.agent_id);
                let _ = store.close();
                finish_background_failure(&events, &context, &request, reason);
                return;
            }
        }
        let mut child_messages = request.initial_messages.clone();
        if let Some(hook) = child_host.run_hook(
            "context_inject",
            serde_json::json!({
                "hook": "context_inject",
                "sessionId": request.agent_id,
                "turnId": turn_id,
                "text": prompt,
                "phase": "turn_start",
            }),
        ) {
            for note in hook
                .get("notes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(note) = note.as_str().filter(|note| !note.trim().is_empty()) {
                    let _ = store.append_context_note(note.to_owned(), "plugin");
                    child_messages.push(serde_json::json!({ "role": "user", "content": note }));
                }
            }
        }
        let mut log = meow_core::SessionLog::new(&mut store);
        let child_plan = meow_core::turn::TurnPlan {
            session_id: request.agent_id.clone(),
            turn_id,
            text: prompt,
            queue_id: None,
            provider: request.role.provider.clone(),
            messages: child_messages,
            tools: request.role.tools.clone(),
            approval_mode: request.role.approval_mode.clone(),
            workspace: request.workspace.clone(),
            images: Vec::new(),
            documents: Vec::new(),
        };
        let _ = child_host.run_hook(
            "turn_start",
            serde_json::json!({
                "hook": "turn_start",
                "sessionId": child_plan.session_id,
                "turnId": child_plan.turn_id,
                "text": child_plan.text,
            }),
        );
        let outcome =
            meow_core::turn::run_turn(&mut child_host, &mut log, &runner, &child_plan).await;
        let _ = child_host.run_hook(
            "turn_end",
            serde_json::json!({
                "hook": "turn_end",
                "sessionId": child_plan.session_id,
                "turnId": child_plan.turn_id,
                "status": outcome.status,
                "error": outcome.error,
            }),
        );
        let ended_at = child_host.now_iso();
        let ended_ms = child_host.now_ms();
        let reason = if outcome.status == "aborted" {
            meow_events::SteerDropReason::Aborted
        } else {
            meow_events::SteerDropReason::Completed
        };
        for steer in child_host.take_steer_messages() {
            child_host.steer_dropped(&steer, reason);
        }
        drop(child_host);
        let (report, usage) = meow_core::turn::child_report_and_usage(&store);
        let _ = store.close();
        let status = meow_core::turn::map_subagent_status(outcome.status, false);
        let duration_ms = (ended_ms - request.started_at_ms).max(0.0) as u64;
        let completion = request.completion(
            status,
            report,
            outcome.error.clone(),
            ended_at,
            duration_ms,
            usage,
        );
        let hook_status = completion.status;
        let hook_error = completion.error.clone();
        let hook_duration = completion.duration_ms;
        deliver_background_completion(&events, &context, completion);
        emit_subagent_stop_hook(&request, hook_status, hook_error.as_deref(), hook_duration);
    });
}

fn finish_background_failure(
    events: &Arc<EventHub>,
    context: &BackgroundContext,
    request: &meow_core::turn::BackgroundSubagentRequest,
    error: String,
) {
    let mut clock = meow_session::SystemClock;
    let ended_at = meow_session::Clock::now_iso(&mut clock);
    let completion = request.completion(
        meow_events::SubagentStatus::Failed,
        String::new(),
        Some(error),
        ended_at,
        0,
        None,
    );
    let hook_error = completion.error.clone();
    deliver_background_completion(events, context, completion);
    emit_subagent_stop_hook(
        request,
        meow_events::SubagentStatus::Failed,
        hook_error.as_deref(),
        0,
    );
}

/// 后台 / 并行子 Agent 的 `subagent_stop` 观察 hook（↔ `completeSubagent` 的 finally）。
fn emit_subagent_stop_hook(
    request: &meow_core::turn::BackgroundSubagentRequest,
    status: meow_events::SubagentStatus,
    error: Option<&str>,
    duration_ms: u64,
) {
    let mut event = serde_json::json!({
        "hook": "subagent_stop",
        "sessionId": request.parent_session_id,
        "agentId": request.agent_id,
    });
    if let Some(object) = event.as_object_mut() {
        if !request.agent_type.is_empty() {
            object.insert(
                "agentType".to_owned(),
                Value::from(request.agent_type.as_str()),
            );
        }
        object.insert(
            "description".to_owned(),
            Value::from(request.description.as_str()),
        );
        let status_text = match status {
            meow_events::SubagentStatus::Completed => "completed",
            meow_events::SubagentStatus::Failed => "failed",
            _ => "aborted",
        };
        object.insert("status".to_owned(), Value::from(status_text));
        if let Some(error) = error.filter(|error| !error.is_empty()) {
            object.insert("error".to_owned(), Value::from(error));
        }
        object.insert("durationMs".to_owned(), Value::from(duration_ms as f64));
    }
    let _ = crate::node_peer::run_hook("subagent_stop", event, None);
}

fn deliver_background_completion(
    events: &Arc<EventHub>,
    context: &BackgroundContext,
    completion: meow_core::turn::BackgroundCompletion,
) {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&completion.event.to_json_string())
    {
        events.publish(&value);
    }
    if !context.foreground {
        note_background_completion(&completion);
    }
    let agent_id = completion.agent_id.clone();
    if !context.foreground {
        background_live_add(-1);
    }
    // 先撤活跃登记再通知父会话：结算线程会立刻判 `has_live_children` 决定是否补生成标题。
    child_forget(&agent_id);
    (context.sink)(completion);
}

#[cfg(test)]
mod tests {
    use super::RuntimeState;
    use meow_core::compaction_hook::{COMPACTION_COOLDOWN_MS, COMPACTION_FAILURE_LIMIT};

    #[test]
    fn compaction_failures_count_then_cooldown_after_two_in_a_row() {
        let mut state = RuntimeState::default();
        state.record_compaction(false, 0.0);
        assert_eq!(state.compaction.failures, 1);
        assert!(!state.compaction.circuit_broken(0.0));
        state.record_compaction(false, 0.0);
        assert_eq!(state.compaction.failures, 2);
        // 连续两次失败 → 10 分钟冷却，streak 归零
        assert_eq!(state.compaction.cooldown_until_ms, COMPACTION_COOLDOWN_MS);
        assert_eq!(state.compaction_streak, 0);
        assert!(state.compaction.circuit_broken(1.0));
        assert!(!state.compaction.circuit_broken(COMPACTION_COOLDOWN_MS));
        // 成功一次清零次数与连击；冷却时间戳按 Node 保留（到期自然失效）
        state.record_compaction(true, 0.0);
        assert_eq!(state.compaction.failures, 0);
        assert_eq!(state.compaction_streak, 0);
        assert_eq!(state.compaction.cooldown_until_ms, COMPACTION_COOLDOWN_MS);
        // 次数到顶也熔断（不依赖冷却）
        state.compaction.failures = COMPACTION_FAILURE_LIMIT;
        assert!(state.compaction.circuit_broken(0.0));
    }

    use std::path::PathBuf;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-turn-host-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn call(name: &str, arguments: &str) -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    #[test]
    fn plan_mode_blocks_writes_outside_plans_and_commands() {
        let dir = temp_dir("plan-mode");
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        let hub = Arc::new(EventHub::new());
        let runner = HostToolRunner::new(&dir, "auto", AbortFlag::new())
            .with_chat_mode("plan")
            .with_event_channel(hub.clone(), Some("trace-plan".to_owned()))
            .with_session_id("sess-plan");
        let blocked = runner.execute(&call(
            "write_file",
            r#"{"path":"a.txt","content":"nope\n"}"#,
        ));
        assert!(!blocked.ok);
        assert!(
            blocked.output.contains("plan mode only allows"),
            "{}",
            blocked.output
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "hello\n"
        );
        let command = runner.execute(&call("run_command", r#"{"command":"echo hi"}"#));
        assert!(!command.ok);
        assert!(command.output.contains("plan mode"), "{}", command.output);
        let read = runner.execute(&call("read_file", r#"{"path":"a.txt"}"#));
        assert!(read.ok, "{}", read.output);
        std::fs::create_dir_all(dir.join("plans")).unwrap();
        let allowed = runner.execute(&call(
            "write_file",
            r#"{"path":"plans/p.md","content":"steps\n"}"#,
        ));
        assert!(allowed.ok, "{}", allowed.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("plans").join("p.md")).unwrap(),
            "steps\n"
        );
        let frames: Vec<String> = hub
            .subscribe()
            .replay
            .iter()
            .map(|frame| frame.frame.to_string())
            .collect();
        assert!(
            frames.iter().any(|frame| {
                frame.contains("\"type\":\"plan_documented\"")
                    && frame.contains("\"sessionId\":\"sess-plan\"")
                    && frame.contains("plans")
                    && frame.contains("\"traceId\":\"trace-plan\"")
            }),
            "{frames:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_job_exit_emits_event_and_spools_context_note() {
        let dir = temp_dir("job-exit");
        let hub = Arc::new(EventHub::new());
        let spool = meow_session::SessionWriteSpool::default();
        let runner = HostToolRunner::new(&dir, "auto", AbortFlag::new())
            .with_event_channel(hub.clone(), Some("trace-job".to_owned()))
            .with_session_id("sess-job")
            .with_write_spool(Some(spool.clone()));
        let outcome = runner.execute(&call(
            "run_command",
            r#"{"command":"echo job-done","background":true}"#,
        ));
        assert!(outcome.ok, "{}", outcome.output);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let frames: Vec<String> = hub
                .subscribe()
                .replay
                .iter()
                .map(|frame| frame.frame.to_string())
                .collect();
            if frames
                .iter()
                .any(|frame| frame.contains("\"type\":\"job_exited\""))
            {
                assert!(
                    frames.iter().any(|frame| {
                        frame.contains("\"sessionId\":\"sess-job\"")
                            && frame.contains("\"traceId\":\"trace-job\"")
                            && frame.contains("\"jobId\":\"job-")
                    }),
                    "{frames:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "job_exited event was not emitted: {frames:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let pending = spool.pending();
        assert!(
            pending.iter().any(|write| matches!(
                write,
                meow_session::SpooledWrite::ContextNote { content, source }
                    if source == "job" && content.contains("Background job job-")
            )),
            "{pending:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_only_blocks_write_tools_before_they_touch_disk() {
        let dir = temp_dir("read-only");
        let runner = HostToolRunner::new(&dir, "read-only", AbortFlag::new());
        let outcome = runner.execute(&call(
            "write_file",
            r#"{"path":"a.txt","content":"nope\n"}"#,
        ));
        assert!(!outcome.ok);
        assert_eq!(
            outcome.output,
            "Tool write_file blocked: the session is in read-only mode."
        );
        assert!(!dir.join("a.txt").exists());
        // 只读工具照常放行
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        let outcome = runner.execute(&call("read_file", r#"{"path":"a.txt"}"#));
        assert!(outcome.ok);
        assert_eq!(outcome.output, "1: hello\n2: ");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 模型声明了 image 模态时，`read_file` 必须把图片作为附件返回，而不是落到文本通道报
    /// 「looks like a binary file」（Issue #15：1.7.0 转 Rust 后 provider 模态没注入）。
    #[test]
    fn read_file_attaches_images_when_vision_is_enabled() {
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0xda, 0x63, 0x64, 0x60, 0xf8, 0x5f, 0x0f, 0x00, 0x02, 0x87, 0x01, 0x80, 0xeb, 0x47,
            0xba, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let dir = temp_dir("vision");
        std::fs::write(dir.join("pic.png"), PNG).unwrap();
        let target = r#"{"path":"pic.png"}"#;

        let vision = HostToolRunner::new(&dir, "auto", AbortFlag::new()).with_vision(true);
        let outcome = vision.execute(&call("read_file", target));
        assert!(outcome.ok, "{}", outcome.output);
        assert!(outcome.output.contains("is attached"), "{}", outcome.output);
        assert_eq!(outcome.images.len(), 1);
        assert_eq!(outcome.images[0]["mimeType"], "image/png");

        // 没有图片模态时保持原行为：落到文本通道并给出二进制提示
        let text_only = HostToolRunner::new(&dir, "auto", AbortFlag::new());
        let outcome = text_only.execute(&call("read_file", target));
        assert!(!outcome.ok);
        assert!(outcome.output.contains("looks like a binary file"));
        assert!(outcome.images.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 用户显式附加的文件 / 文件夹（工作区外）要成为只读根：文本与图片都能直接读。
    #[test]
    fn attachment_roots_allow_reading_outside_the_workspace() {
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0xda, 0x63, 0x64, 0x60, 0xf8, 0x5f, 0x0f, 0x00, 0x02, 0x87, 0x01, 0x80, 0xeb, 0x47,
            0xba, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let workspace = temp_dir("roots-workspace");
        let attached = temp_dir("roots-attached");
        std::fs::write(attached.join("note.txt"), "outside\n").unwrap();
        std::fs::write(attached.join("pic.png"), PNG).unwrap();
        let text_path = attached.join("note.txt");
        let image_path = attached.join("pic.png");
        let message = serde_json::json!({
            "role": "user",
            "content": format!("【附件】note.txt · {}\n【附件】pic.png · {}\n\n看看", text_path.display(), image_path.display()),
        });
        let roots = attachment_read_roots(&[message], "");
        assert_eq!(roots.len(), 2);

        let text_args = serde_json::json!({ "path": text_path.to_string_lossy() }).to_string();
        let image_args = serde_json::json!({ "path": image_path.to_string_lossy() }).to_string();
        let denied = HostToolRunner::new(&workspace, "auto", AbortFlag::new()).with_vision(true);
        let outcome = denied.execute(&call("read_file", &text_args));
        assert!(!outcome.ok);

        let allowed = HostToolRunner::new(&workspace, "auto", AbortFlag::new())
            .with_vision(true)
            .with_extra_read_roots(roots);
        let outcome = allowed.execute(&call("read_file", &text_args));
        assert!(outcome.ok, "{}", outcome.output);
        assert!(outcome.output.contains("1: outside"));

        // 图片附件走媒体分支，根同样要传下去
        let outcome = allowed.execute(&call("read_file", &image_args));
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(outcome.images.len(), 1);
        std::fs::remove_dir_all(&workspace).ok();
        std::fs::remove_dir_all(&attached).ok();
    }

    #[test]
    fn write_mode_dispatches_to_the_write_runner() {
        let dir = temp_dir("write");
        let runner = HostToolRunner::new(&dir, "auto", AbortFlag::new());
        let outcome = runner.execute(&call("write_file", r#"{"path":"a.txt","content":"hi\n"}"#));
        assert!(outcome.ok);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "hi\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn successful_writes_record_mutated_paths_for_mention_reinjection() {
        let dir = meow_tool_read::paths::canonical_path_sync(&temp_dir("mutated"));
        let runtime: SharedRuntime = Arc::new(std::sync::Mutex::new(Default::default()));
        let mut runner = HostToolRunner::new(&dir, "auto", AbortFlag::new());
        runner.runtime = Some(runtime.clone());
        let outcome = runner.execute(&call("write_file", r#"{"path":"a.txt","content":"hi\n"}"#));
        assert!(outcome.ok, "{}", outcome.output);
        let key = crate::file_mentions::path_key(&dir.join("a.txt").to_string_lossy());
        assert!(runtime.lock().unwrap().mutated_paths.contains(&key));
        // 删除 / 其他写类不在 Node 的 noteMutatedPath 名单里，不登记
        let outcome = runner.execute(&call("delete_file", r#"{"path":"a.txt"}"#));
        assert!(outcome.ok, "{}", outcome.output);
        assert!(runtime.lock().unwrap().mutated_paths.contains(&key));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn child_runner_bypasses_root_profile_and_harness_allowlists() {
        let dir = temp_dir("child-guards");
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        let runner = HostToolRunner::new(&dir, "auto", AbortFlag::new())
            .with_harness_tools(Some(vec!["read_file".to_owned()]))
            .with_profile_tools(
                Some(vec!["read_file".to_owned()]),
                "标准 Agent",
                vec!["read_file".to_owned()],
            );
        let call = call("list_dir", "{}");
        // 根 runner 按根白名单拒绝；子 Agent 的 AllowedToolsRunner 另行按角色目录放行，
        // 不能被根架构图 rootAgentTools / 根档位继续卡住。
        assert!(!runner.execute(&call).ok);
        let outcome = runner.execute_child(&call, false);
        assert!(outcome.ok, "{}", outcome.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn abort_flag_is_shared_with_the_runner() {
        let dir = temp_dir("abort");
        let abort = AbortFlag::new();
        let runner = HostToolRunner::new(&dir, "auto", abort.clone());
        assert!(!runner.should_abort());
        abort.abort();
        assert!(runner.should_abort());
        abort.reset();
        assert!(!runner.should_abort());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 桥接审批记录走 `take_approval_records` 收割：`run_code` 的子调用审批
    /// （auto 放行也落一条 `approval`）触发后，一次收割取走全部记录。
    #[test]
    fn bridge_approval_records_are_drained_after_execute() {
        let dir = temp_dir("records");
        let mut runner = HostToolRunner::new(&dir, "auto", AbortFlag::new());
        runner.events = Some(Arc::new(EventHub::new()));
        runner.session_id = Some("session-1".to_owned());
        let outcome = runner.execute(&call(
            "run_code",
            r#"{"code":"return await meow.write(\"out.txt\", \"hi\");"}"#,
        ));
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("out.txt")).expect("bridged write"),
            "hi"
        );
        let records = runner.take_approval_records();
        assert_eq!(
            records,
            vec![meow_core::tools::ApprovalLogRecord::Resolved {
                call_id: "call-1:host:1".to_owned(),
                tool: "write_file".to_owned(),
                input: serde_json::json!({"path": "out.txt", "content": "hi"}),
                approved: true,
                reason: Some("writable_root".to_owned()),
            }]
        );
        assert!(runner.take_approval_records().is_empty(), "收割后队列清空");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 父回合「停止」只取消本会话的子 Agent，别的会话正在跑的不能误伤。
    #[test]
    fn session_abort_cancels_only_its_own_running_children() {
        use meow_providers::net::CancelToken;
        let first = CancelToken::new();
        let second = CancelToken::new();
        let (steer_tx_1, _steer_rx_1) = std::sync::mpsc::sync_channel(8);
        let (steer_tx_2, _steer_rx_2) = std::sync::mpsc::sync_channel(8);
        {
            let mut table = child_cancels()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            table.insert(
                "unit-child-1".to_owned(),
                ChildEntry {
                    parent_session: "unit-session-1".to_owned(),
                    token: first.clone(),
                    steer_tx: steer_tx_1,
                    steer_rx: None,
                },
            );
            table.insert(
                "unit-child-2".to_owned(),
                ChildEntry {
                    parent_session: "unit-session-2".to_owned(),
                    token: second.clone(),
                    steer_tx: steer_tx_2,
                    steer_rx: None,
                },
            );
        }
        assert_eq!(cancel_children_of("unit-session-1"), 1);
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        assert!(cancel_child("unit-child-2"));
        assert!(second.is_cancelled());
        assert!(!cancel_child("unit-child-missing"));
        let mut table = child_cancels()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.remove("unit-child-1");
        table.remove("unit-child-2");
    }
}
