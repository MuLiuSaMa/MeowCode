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
    steer_tx: std::sync::mpsc::Sender<meow_core::turn::SubagentSteer>,
    steer_rx: Option<std::sync::mpsc::Receiver<meow_core::turn::SubagentSteer>>,
}

fn child_cancels() -> &'static std::sync::Mutex<std::collections::HashMap<String, ChildEntry>> {
    static TABLE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ChildEntry>>,
    > = std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 取消一个正在运行的子 Agent；不在表里（已结束 / 不存在）返回 false。
pub(crate) fn cancel_child(agent_id: &str) -> bool {
    let token = child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(agent_id)
        .map(|entry| entry.token.clone());
    match token {
        Some(token) => {
            token.cancel();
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
    let table = child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut cancelled = 0;
    for entry in table.values() {
        if entry.parent_session == session_id {
            entry.token.cancel();
            cancelled += 1;
        }
    }
    cancelled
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
/// 返回 `(steerId, 父会话 id)`；不在活跃表里返回 `None`（404，与 Node 一致）。
pub(crate) fn steer_child(agent_id: &str, text: &str) -> Option<(String, String)> {
    let mut table = child_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let parent_session = table.get(agent_id)?.parent_session.clone();
    let steer_id = meow_session::IdSource::next_uuid(&mut meow_session::RandomIds::default());
    let message = meow_core::turn::SubagentSteer {
        id: steer_id.clone(),
        text: text.to_owned(),
    };
    let sent = table
        .get(agent_id)
        .map(|entry| entry.steer_tx.send(message).is_ok())
        .unwrap_or(false);
    if !sent {
        table.remove(agent_id);
        return None;
    }
    Some((steer_id, parent_session))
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
        }
    }

    /// 会话模式（`default` / `plan` / `goal`）：由回合入口按 `session_settings.mode` 传入。
    pub fn with_chat_mode(mut self, chat_mode: &str) -> Self {
        self.chat_mode = chat_mode.to_owned();
        self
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
        runner.mcp = self.mcp.clone();
        runner.misc = runner
            .misc
            .clone()
            .with_lsp_diagnostics()
            .with_tool_search(runner.mcp.clone());
        runner
    }
}

impl TurnHost for ServerTurnHost {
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
        if let (Some(trace_id), Some(object)) = (self.trace_id.as_deref(), value.as_object_mut()) {
            object.insert("traceId".to_owned(), Value::from(trace_id));
        }
        self.events.publish(&value);
    }

    fn live_events(&self) -> Option<Arc<dyn Fn(MeowEvent) + Send + Sync>> {
        // 与 `emit` 同一套线上形状：诊断先看原始事件，traceId 后补，再进广播中心。
        let events = Arc::clone(&self.events);
        let diagnostics = self.diagnostics.clone();
        let trace_id = self.trace_id.clone();
        Some(Arc::new(move |event: MeowEvent| {
            diagnostics.on_event(&event);
            let mut value: Value = serde_json::from_str(&event.to_json_string())
                .expect("MeowEvent::to_json_string always produces valid JSON");
            if let (Some(trace_id), Some(object)) = (trace_id.as_deref(), value.as_object_mut()) {
                object.insert("traceId".to_owned(), Value::from(trace_id));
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
        _session_id: &str,
        call_id: &str,
        questions: &[meow_events::AskUserQuestion],
    ) -> Vec<String> {
        let empty = || questions.iter().map(|_| String::new()).collect::<Vec<_>>();
        if self.abort.is_aborted() {
            return empty();
        }
        let broker = crate::ask_broker::shared();
        let receiver = broker.register(call_id);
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
        let (steer_tx, steer_rx) = std::sync::mpsc::channel();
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
    /// 审批事件出口：`run_code` 桥接审批要 emit `approval_required` / `approval_resolved`。
    events: Option<Arc<EventHub>>,
    trace_id: Option<String>,
    /// 会话 id：桥接审批事件的 `sessionId`。
    session_id: Option<String>,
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
}

impl HostToolRunner {
    /// 会话模式（`chat` / `plan` / `goal`）：由回合入口按会话的 `session_settings.mode` 传入。
    pub fn with_chat_mode(mut self, chat_mode: &str) -> Self {
        self.chat_mode = chat_mode.to_owned();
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

    pub fn new(workspace: impl AsRef<Path>, approval_mode: &str, abort: AbortFlag) -> Self {
        let workspace = workspace.as_ref().to_path_buf();
        let allow_outside_workspace = approval_mode == "full";
        let mut read = ReadOnlyRunner::new(workspace.clone());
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
            workspace,
            read,
            write,
            read_only: approval_mode == "read-only",
            approval_mode: approval_mode.to_owned(),
            chat_mode: "chat".to_owned(),
            events: None,
            trace_id: None,
            session_id: None,
            approval_records: Arc::new(std::sync::Mutex::new(Vec::new())),
            diagnostics: None,
            abort,
            misc,
            media,
            mcp: None,
            jobs: Some(Arc::new(meow_tool_exec::jobs::create_local_job_manager())),
            authoring,
        }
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

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// 宿主注册的动态工具（已安装插件 / `create_plugin` 产出的工具）。
    ///
    /// 语义对齐 Node `executeTool`：动态工具先于内置分发；`requiresApproval` 的调用
    /// 在非 `full` 档逐调用问用户（与 `run_code` 同一个 broker、同一组事件与日志），
    /// 只读会话里这类调用直接拒绝。宿主离线 / 工具未注册 → `None`，交给本地分发。
    fn plugin_dynamic(&self, call: &ToolCallInput) -> Option<ToolOutcome> {
        let requires_approval = crate::node_peer::dynamic_tool_approval(&call.name)?;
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
        if requires_approval && !allow_outside {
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
            let abort = self.abort.clone();
            let trace_id = self.trace_id.clone();
            let diagnostics = self.diagnostics.clone();
            let channel = crate::tool_exec::BridgeApproval {
                session_id: session_id.clone(),
                parent_call_id: call.id.clone(),
                decider: Arc::new(move |request| {
                    let mut policy = crate::approvals::InteractiveApproval::new(
                        crate::approvals::shared(),
                        abort.clone(),
                    );
                    policy.decide(request)
                }),
                emitter: Arc::new(move |value: &Value| {
                    let mut value = value.clone();
                    if let (Some(trace_id), Some(object)) =
                        (trace_id.as_deref(), value.as_object_mut())
                    {
                        object.insert("traceId".to_owned(), Value::from(trace_id));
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
                tool: call.name.clone(),
                input: input_value.clone(),
                diff: None,
            };
            crate::tool_exec::push_approval_record(
                &channel,
                ApprovalLogRecord::Requested {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    input: input_value.clone(),
                    diff: None,
                },
            );
            crate::tool_exec::emit_event(
                &channel,
                &meow_core::approval::approval_required_event(&request, None),
            );
            let decision = (channel.decider)(&request);
            crate::tool_exec::emit_event(
                &channel,
                &meow_core::approval::approval_resolved_event(
                    &channel.session_id,
                    &call.id,
                    &decision,
                ),
            );
            crate::tool_exec::push_approval_record(
                &channel,
                ApprovalLogRecord::Resolved {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    input: input_value,
                    approved: decision.is_approved(),
                    reason: None,
                },
            );
            if !decision.is_approved() {
                return Some(ToolOutcome::text(
                    crate::tool_exec::denial_output(&decision),
                    false,
                ));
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
        if self.read_only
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
        if READ_TOOLS.contains(&call.name.as_str()) {
            self.read.execute(call)
        } else if call.name == "run_command" {
            crate::tool_exec::run_command_tool(
                &self.workspace,
                call,
                self.abort.handle(),
                self.jobs.as_ref(),
            )
        } else if call.name == "job" {
            crate::tool_exec::run_job_tool(self.jobs.as_ref(), call, &|| self.abort.is_aborted())
        } else if call.name == "run_code" {
            // 沙箱子集：读走沙箱内实现，写/命令按审批档决定是否桥到宿主；
            // 有事件出口 + 会话 id 时逐调用走审批（`ask` 档也桥接）。
            let approval = match (self.events.clone(), self.session_id.clone()) {
                (Some(events), Some(session_id)) => {
                    let abort = self.abort.clone();
                    let trace_id = self.trace_id.clone();
                    let diagnostics = self.diagnostics.clone();
                    Some(crate::tool_exec::BridgeApproval {
                        session_id,
                        parent_call_id: call.id.clone(),
                        decider: Arc::new(move |request| {
                            let mut policy = crate::approvals::InteractiveApproval::new(
                                crate::approvals::shared(),
                                abort.clone(),
                            );
                            policy.decide(request)
                        }),
                        emitter: Arc::new(move |value: &Value| {
                            let mut value = value.clone();
                            if let (Some(trace_id), Some(object)) =
                                (trace_id.as_deref(), value.as_object_mut())
                            {
                                object.insert("traceId".to_owned(), Value::from(trace_id));
                            }
                            events.publish(&value);
                        }),
                        records: Some(Arc::clone(&self.approval_records)),
                        diagnostics,
                    })
                }
                _ => None,
            };
            crate::tool_exec::run_code_tool_with_approval(
                &self.workspace,
                call,
                self.abort.handle(),
                self.jobs.as_ref(),
                &self.approval_mode,
                &self.chat_mode,
                approval.as_ref(),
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
            } else if let Some(outcome) = self.plugin_dynamic(call) {
                outcome
            } else {
                self.write.execute(call)
            }
        } else if let Some(outcome) = self.plugin_dynamic(call) {
            outcome
        } else {
            self.write.execute(call)
        }
    }

    /// 沙箱逃逸的重跑：只有 `run_command` 真会套沙箱，其余工具原样执行。
    fn execute_sandbox_override(&self, call: &ToolCallInput, bypass: bool) -> ToolOutcome {
        if call.name == "run_command" && !self.read_only {
            crate::tool_exec::run_command_tool_with(
                &self.workspace,
                call,
                self.abort.handle(),
                self.jobs.as_ref(),
                bypass,
            )
        } else {
            self.execute(call)
        }
    }

    fn should_abort(&self) -> bool {
        self.abort.is_aborted()
    }

    /// 桥接审批的会话日志记录：`meow-core` 在 `execute` 返回后收割。
    fn take_approval_records(&self) -> Vec<ApprovalLogRecord> {
        let mut records = self
            .approval_records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *records)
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
        let mut runner = inner
            .runner(&workspace, &request.role.approval_mode)
            .with_session_id(&request.agent_id)
            .with_context_usage_cell(cell)
            .with_context_compaction_request(manual_compaction)
            .with_remote_jobs_if_configured();
        if let Ok(sessions_dir) = std::env::var("MEOWCODE_SESSIONS_DIR") {
            if !sessions_dir.trim().is_empty() {
                runner = runner
                    .with_session_search(sessions_dir, Some(request.parent_session_id.clone()));
            }
        }
        let meta = meow_events::AgentEventMeta {
            agent_id: Some(request.agent_id.clone()),
            parent_session_id: Some(request.parent_session_id.clone()),
            agent_description: Some(request.description.clone()),
        };
        let cancel = child_token(&request.agent_id);
        let steer = child_steer_receiver(&request.agent_id);
        let mut child_host = meow_core::turn::SubagentHost::for_child(
            &mut inner,
            meta,
            Some(request.task_config.clone()),
            cancel,
            steer,
        );
        let mut log = meow_core::SessionLog::new(&mut store);
        let turn_id = meow_session::IdSource::next_uuid(&mut meow_session::RandomIds::default());
        let child_plan = meow_core::turn::TurnPlan {
            session_id: request.agent_id.clone(),
            turn_id,
            text: request.prompt.clone(),
            queue_id: None,
            provider: request.role.provider.clone(),
            messages: request.initial_messages.clone(),
            tools: request.role.tools.clone(),
            approval_mode: request.role.approval_mode.clone(),
            workspace: request.workspace.clone(),
            images: Vec::new(),
            documents: Vec::new(),
        };
        let outcome =
            meow_core::turn::run_turn(&mut child_host, &mut log, &runner, &child_plan).await;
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
        deliver_background_completion(&events, &context, completion);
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
    deliver_background_completion(events, context, completion);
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
    (context.sink)(completion);
    child_forget(&agent_id);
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
        let (steer_tx_1, _steer_rx_1) = std::sync::mpsc::channel();
        let (steer_tx_2, _steer_rx_2) = std::sync::mpsc::channel();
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
