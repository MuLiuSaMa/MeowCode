//! 回合状态机（薄循环）：轮次迭代、流式请求、工具批调度、收尾。
//!
//! 与 `agent-loop.ts` 的分工一致：审批、上下文治理、子 Agent 编排、持久化细节都在宿主
//! （[`TurnHost`] + [`SessionLog`]），循环只负责「请求 → 流 → 工具 → 再请求 → 收尾」。
//!
//! # 当前范围
//!
//! 已对齐 `fixtures/turn/` 的 `text` / `read-tool` / `approval` 三个用例：**事件序列、出站请求体、
//! 整份会话文件**逐字节一致（`tests/turn_contract.rs`）。这包括：
//!
//! - **流中提前执行只读工具**（`midstreamToolExec`，Node 默认开）：参数闭合就落
//!   `tool_call_started`，事件顺序是「实时用量 → tool_started → output/finished → 最终用量」；
//! - 回合级的 `tokensPerSecond`（轮首计时 → assistant 落盘后算速度）与 `metrics`；
//! - 缓存诊断的 `cacheState` / `cacheReason`（同一状态不重复发 reason）；
//! - **半截回答检查点**（`fixtures/partial/`）：正文 / 思考增量按 Node 的 1s / 2KB 闸门写
//!   `.partial/<会话 id>.json`，轮次落盘后清、回合异常时补成 assistant 消息再清
//!   （`tests/partial_contract.rs`）；
//! - 思考时长（`thinkingMs`：首个正文增量结算一次，`thinking_complete` / `message_complete` 都带）。
//!
//! 已经接上的治理（`tests/governance_turn.rs`，fixture 在 `fixtures/context/turn/`）：
//!
//! - **轮首裁剪**（`agent-loop.ts:321-360`）：`repairToolPairs` → 输出预算 → `trimMessages`
//!   → 再钳制 → 裁完仍放不下就抛 `PromptTooLargeError`；裁剪后的列表继续用于后续轮次；
//! - **前缀快照**（`runtime.ts:4675` 的 `noteRequestStart`）：按实际发送的 tools + system
//!   算分段指纹，回合内逐请求比对；
//! - **缓存诊断**（`runtime.ts:5225`）：`classifyCache` 带上前缀变化 / 空闲时长 /
//!   按模型分档的最小可缓存长度，并按 `emittedCacheStates` 去重 reason。
//!
//! 已经接上的压缩（`tests/compaction_turn.rs`，fixture 在 `fixtures/context/compaction-turn/`）：
//!
//! - **溢出触发**（`agent-loop.ts:455-478`）：请求被服务商判成上下文溢出才压缩 ——
//!   裁完仍放不下（`PromptTooLargeError`）是入口拒绝，不是压缩；
//! - **摘要请求 + 插入**（`runtime.ts:7478` → `performCompaction` → `createCompactionSummary`）：
//!   另发一次摘要请求（复用主前缀或专用降级梯），把摘要按 `compaction_summary` 插到重建
//!   消息的头部，再重发正式请求；摘要失败退到零模型兜底（[`crate::compaction_hook`]）；
//! - **失败那一轮的用量撤回**（`retractPendingUsage`）：溢出失败没有 usage，重发前补一条
//!   `usage(retracted)`。
//!
//! 刻意还没接的（都是「加能力」，不是「改口径」）：
//!
//! - 压缩的服务端原生路径 / 后台预热 / 主动压缩档 / 熔断 / 计划快照与已碰文件清单：
//!   见 [`crate::compaction_hook`] 模块头的「未接的部分」；
//! - `task` 的 resume / fork / wait / list / interrupt / stop 与后台派发：回合循环只接了
//!   前台 `spawn`（独立子会话、独立 agentId、并发准入、结果回传），其余模式回一条明确的
//!   不可用回执（`unsupported_task_mode_receipt`）；
//! - 写类工具的审批门禁（审批往返本身已对齐 `approval` 用例）。

use std::collections::HashMap;
use std::path::Path;

use meow_context::compaction::estimate_request_input_tokens;
use meow_context::estimate::{estimate_messages_tokens, estimate_tool_definitions_tokens};
use meow_events::{
    AgentEventMeta, CacheState, MeowEvent, SubagentStatus, TurnStatus, TurnUsageTotals,
    UsageSummary,
};
use meow_protocol::{AssistantMessage, TokenUsage};
use meow_providers::model_request::{BuildOptions, build_stream_request};
use meow_providers::net::{Client, Protocol, SendOptions};
use meow_session::json::{JsObject, JsValue};
use meow_session::{CreateOptions, SessionStore};
use serde_json::{Value, json};

use crate::compaction_hook;
use crate::context_hook::{self, TurnGovernance};
use crate::events;
use crate::governance;
use crate::session_log::{SessionLog, TurnStartInput};
use crate::task::{
    self, TaskContext, TaskDispatch, TaskMode, TaskPreparation, TaskResult, TaskState,
};
use crate::tools::{self, ChildToolScope, ToolCallInput, ToolRunner};
use std::path::PathBuf;

/// fork 契约：子 Agent 复制父历史后追加在尾部（不动前缀），只约束交互方式。
///
/// 对应 Node `FORK_CONTRACT_NOTE`（`runtime.ts:250`）。
const FORK_CONTRACT_NOTE: &str = "Runtime context: [fork] You are a fork of the main conversation. You cannot ask the user questions; return a report instead. Keep the parent's speech style.";

/// 一个回合的输入（宿主准备好的部分）。
#[derive(Debug, Clone)]
pub struct TurnPlan {
    pub session_id: String,
    pub turn_id: String,
    /// 本轮用户消息文本
    pub text: String,
    /// 排队项的 id：这一轮是在交付一条排队消息（或重发恢复的排队项）时才有。
    /// `turn_start` 落 `queueId` 而不是 `text`（`runtime.ts` 的 `appendTurnStart` 展开），
    /// `recoveredQueue` 靠它把这条排队项判成已交付。
    pub queue_id: Option<String>,
    /// provider 配置（与 Node 同形的 JSON：`id` / `protocol` / `baseUrl` / `model` / `maxTokens` …）
    pub provider: Value,
    /// system + 历史消息（**不含**本轮用户消息；循环会自己追加）
    pub messages: Vec<Value>,
    /// 工具定义（逐字节来自 `meow-tools`）
    pub tools: Vec<Value>,
    pub approval_mode: String,
    /// 会话工作区（审批事件里的 `workspace` 与预览 diff 的根）
    pub workspace: Option<String>,
    /// 本轮用户消息带的图片（`ToolImage`：`{data,mimeType}`），落会话与请求同一份
    pub images: Vec<Value>,
    /// 本轮用户消息带的文档（`ToolDocument`：`{name,mimeType,data}`）
    pub documents: Vec<Value>,
}

/// 回合结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub status: &'static str,
    pub error: Option<String>,
    /// 本回合发出的工具调用条数（含失败/中止）
    pub tool_calls: usize,
}

/// 子 Agent 运行中用户插话的一条消息（`POST /session/subagents/:id/steer`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentSteer {
    pub id: String,
    pub text: String,
}

/// 后台子 Agent 的启动请求：宿主拿到后在自己的线程里跑子回合，完成时回调结算。
pub struct BackgroundSubagentRequest {
    pub parent_session_id: String,
    pub agent_id: String,
    pub call_id: String,
    pub description: String,
    pub agent_type: String,
    pub prompt: String,
    pub started_at: String,
    pub started_at_ms: f64,
    /// 子回合的初始消息（spawn = 角色 system 提示词；fork = 父会话前缀）
    pub initial_messages: Vec<Value>,
    /// 后台派发（true）还是前台并行（false）：决定汇总条目 / 完成事件的 `background` 与注记。
    pub background: bool,
    pub role: SubagentRoleConfig,
    pub child_path: PathBuf,
    /// `TurnPlan.workspace` 同口径（字符串路径）
    pub workspace: Option<String>,
    pub task_config: TaskConfig,
    pub trace_id: String,
}

/// 后台子 Agent 的完成结算：交给父会话线程写盘并广播。
#[derive(Clone)]
pub struct BackgroundCompletion {
    pub parent_session_id: String,
    pub agent_id: String,
    pub status: SubagentStatus,
    pub report: String,
    pub error: Option<String>,
    pub usage: Option<UsageSummary>,
    pub ended_at: String,
    pub duration_ms: u64,
    /// `subagent` 汇总条目（`status = completed/aborted/failed`）
    pub entry: JsValue,
    /// 父会话流的 `subagent_completed` 事件
    pub event: MeowEvent,
    /// 写进父会话的完成注记（后台 Agent 的结果通过它回到模型上下文）
    pub note: String,
}

impl BackgroundSubagentRequest {
    /// 子回合跑完后的结算数据（键序与前台 `settle_subagent_run` 的 finished 条目一致）。
    pub fn completion(
        &self,
        status: SubagentStatus,
        report: String,
        error: Option<String>,
        ended_at: String,
        duration_ms: u64,
        usage: Option<UsageSummary>,
    ) -> BackgroundCompletion {
        let dispatch = crate::task::TaskDispatch {
            mode: crate::task::TaskMode::Spawn,
            agent_id: self.agent_id.clone(),
            description: self.description.clone(),
            prompt: self.prompt.clone(),
            agent_type: Some(self.agent_type.clone()),
            background: self.background,
            lane_id: None,
            provider: None,
            reasoning_effort: None,
            started_at: self.started_at.clone(),
        };
        let mut finished = JsObject::new();
        finished.set("agentId", JsValue::from(self.agent_id.as_str()));
        finished.set("callId", JsValue::from(self.call_id.as_str()));
        finished.set("description", JsValue::from(self.description.as_str()));
        finished.set("agentType", JsValue::from(self.agent_type.as_str()));
        finished.set("background", JsValue::Bool(self.background));
        finished.set("status", JsValue::from(subagent_status_str(status)));
        finished.set("startedAt", JsValue::from(self.started_at.as_str()));
        finished.set("endedAt", JsValue::from(ended_at.as_str()));
        finished.set("durationMs", JsValue::from(duration_ms as f64));
        if let Some(error) = error.as_deref().filter(|error| !error.is_empty()) {
            finished.set("error", JsValue::from(error));
        }
        if let Some(usage) = usage.as_ref() {
            finished.set("usage", usage_value(usage));
        }
        let event = crate::task::subagent_completed_event(
            &self.parent_session_id,
            &self.call_id,
            &dispatch,
            status,
            &report,
            error.as_deref(),
            &ended_at,
            duration_ms,
            usage.clone(),
        );
        let note = crate::task::background_completion_note(
            &self.description,
            status,
            &report,
            error.as_deref(),
            &self.agent_id,
        );
        BackgroundCompletion {
            parent_session_id: self.parent_session_id.clone(),
            agent_id: self.agent_id.clone(),
            status,
            report,
            error,
            usage,
            ended_at,
            duration_ms,
            entry: JsValue::Object(finished),
            event,
            note,
        }
    }
}

/// 最近一次请求的上下文占用快照（回合循环算好后交给宿主，`context_status` 工具读取）。
#[derive(Clone, Debug, PartialEq)]
pub struct ContextUsageSnapshot {
    pub used_tokens: f64,
    pub context_window: Option<f64>,
    /// `true` = provider 上报过真实输入 token（锚点），否则纯估算
    pub source_usage: bool,
    pub system_tokens: f64,
    pub tool_tokens: f64,
    pub message_tokens: f64,
}

/// 一个 runtime 的 `task` 运行配置（宿主提供；角色提示词/工具表由
/// [`TurnHost::subagent_role_config`] 按 `agent_type` 单独取）。
///
/// `sessions_dir` 是**本 runtime** 的会话根：子会话落在
/// `<sessions_dir>/subagents/<本会话 id>/<agentId>.jsonl`（对齐 Node 的
/// `path.join(this.sessionsDir, "subagents", parentSessionId)`）。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskConfig {
    /// `activeProfile.name`（拒绝文案用）。
    pub profile_name: String,
    /// `effectiveSubagentLimit()`。
    pub max_foreground: u32,
    /// 本 runtime 还剩多少派发预算（根 = 8；子 runtime 由父级扣减）。
    pub budget: u32,
    /// 子 Agent 嵌套深度上限（根档位 `maxSubagentDepth`）。
    pub max_depth: u32,
    /// 当前深度（根 = 0）。
    pub depth: u32,
    pub sessions_dir: String,
    /// 子会话头部与 trace 的 `traceId`（Node 用父会话的 traceId）。
    pub trace_id: String,
    /// 当前档位允许的 `agent_type`（顺序即拒绝文案里的顺序）。
    pub allowed_roles: Vec<String>,
    /// 当前计划（自动派生 prompt 用；空计划不拼）。
    pub plan_steps: Vec<task::PlanStep>,
}

/// 按角色装配子 Agent 的静态输入：提示词、工具目录、provider、审批模式。
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentRoleConfig {
    pub provider: Value,
    pub system_prompt: String,
    pub tools: Vec<Value>,
    pub approval_mode: String,
    /// 验证类角色（verifier / fresh-verifier）：能跑命令，但禁止 `run_code` 的宿主写桥
    /// （Node 的 `denyHostWrites`）。
    pub deny_host_writes: bool,
}

/// 宿主能力：事件出口、时钟、中止信号、id 源、模型传输。
pub trait TurnHost {
    /// 运行一个插件 hook（无插件宿主时返回 `None`）。
    fn run_hook(&self, _name: &str, _event: Value) -> Option<Value> {
        None
    }

    /// 是否有可用的插件 hook 宿主。观察类 hook 的开销（时钟 / HTTP）只在有宿主时付。
    fn hooks_enabled(&self) -> bool {
        false
    }

    /// 某个事件是否装了插件 hook（Node 的 `plugins.hasHooks(name)`）。
    ///
    /// 没有订阅者时跳过请求与事件构造（Node 对高频事件就是这么省开销的）；
    /// `tool_call` 有订阅者时还必须关闭流中提前执行（hook 需要在分派前拦下调用）。
    fn has_hooks(&self, _name: &str) -> bool {
        false
    }

    /// 宿主侧还需要审批的工具（动态插件的 `requiresApproval: true` 等）：
    /// 回合层把它们并入统一审批门禁，避免执行器再弹第二次。
    fn tool_requires_approval(&self, _tool: &str) -> bool {
        false
    }

    /// 计划模式下这次写入是否全部落在 `<workspace>/plans/` 内（Node `withinPlansDir`）。
    fn within_plans_dir(&self, _tool: &str, _input: &Value) -> bool {
        false
    }

    /// 主回合的供应商故障转移候选链（已按设置开关与 `fallbackIds` 过滤，不含当前 provider）。
    fn fallback_candidates(&self, _current_provider_id: &str) -> Vec<Value> {
        Vec::new()
    }

    /// 发一条事件（顺序 = 线上帧顺序）。
    fn emit(&mut self, event: MeowEvent);
    /// 流式事件出口：给了就按帧立即发出（Node 的 `onDelta` 是实时的）；`None` = 收齐后
    /// 统一 `emit`（契约测试的脚本化序列沿用这条路）。
    fn live_events(&self) -> Option<std::sync::Arc<dyn Fn(MeowEvent) + Send + Sync>> {
        None
    }
    /// `Date.now()`：脚本化时钟里**不**前进。
    fn now_ms(&self) -> f64;
    /// `new Date().toISOString()`：脚本化时钟里每次调用前进一格。
    fn now_iso(&mut self) -> String;
    /// `randomUUID()`：轮次 id 等「非条目」的 id。
    fn next_uuid(&mut self) -> String;
    /// 回合是否已中止。
    fn aborted(&self) -> bool {
        false
    }
    /// 传输层取消信号（Node 的 `AbortSignal`）：流式请求中途中止用。
    fn cancel_token(&self) -> Option<meow_providers::net::CancelToken> {
        None
    }
    /// 模型传输（测试注入桩）。
    fn client(&self) -> Client;
    /// 人工审批：宿主决定放行与否（缺省放行，等价于非 ask 模式）。
    fn approve(
        &mut self,
        _request: &crate::approval::ApprovalRequest,
    ) -> crate::approval::ApprovalDecision {
        crate::approval::ApprovalDecision::Approved
    }

    /// `ask_user`：发问并等答案（缺省 = 立刻回一组空答案，等价于无人值守）。
    ///
    /// 宿主负责 emit `ask_user` 事件与「等 `/session/answer` 或回合中止」；返回的 `answers`
    /// 与 `questions` 等长，缺省项按空串处理（Node 的「（未回答）」）。
    fn ask(
        &mut self,
        _session_id: &str,
        _call_id: &str,
        questions: &[meow_events::AskUserQuestion],
    ) -> Vec<String> {
        questions.iter().map(|_| String::new()).collect()
    }

    /// `task` 的运行配置；`None` = 本宿主没有子 Agent 能力（`task` 按普通工具执行）。
    fn task_config(&self) -> Option<TaskConfig> {
        None
    }

    /// 会话模式（`default` / `plan` / `goal`）：计划新鲜度的「建清单」提醒在 plan 模式跳过。
    fn chat_mode(&self) -> &str {
        "chat"
    }

    /// 为某个子 Agent 建独立中止信号（`POST /session/subagents/:id/abort`）。
    /// 缺省 `None` = 不支持单独中止（只能随父回合停止）。
    fn child_cancel(&mut self, _agent_id: &str) -> Option<meow_providers::net::CancelToken> {
        None
    }

    /// 为某个子 Agent 建插话通道（另一半交给 `POST /session/subagents/:id/steer`）。
    fn child_steer(&mut self, _agent_id: &str) -> Option<std::sync::mpsc::Receiver<SubagentSteer>> {
        None
    }

    /// 子 Agent 回合结束：宿主可以回收它的中止信号。
    fn child_finished(&mut self, _agent_id: &str) {}

    /// 每轮请求前的上下文占用快照：宿主存起来供 `context_status` 工具读取。
    fn note_context_usage(&mut self, _usage: ContextUsageSnapshot) {}

    /// 取走 `context_status action=compact` 的压缩请求（宿主侧工具设置、回合线程消费）。
    fn take_manual_compaction(&mut self) -> bool {
        false
    }

    /// 启动一个后台子 Agent（`task background=true`）：宿主负责线程与结算，返回是否接住。
    fn spawn_background_subagent(&mut self, _request: BackgroundSubagentRequest) -> bool {
        false
    }

    /// 启动一个**前台并行**子 Agent（同一批多个 `task`）：父回合等它完成后再回填结果。
    fn spawn_foreground_subagent(
        &mut self,
        _request: BackgroundSubagentRequest,
    ) -> Option<std::sync::mpsc::Receiver<BackgroundCompletion>> {
        None
    }

    /// 取消一个正在运行的子 Agent（`task interrupt/stop`）：清的是它的流，父回合不动。
    fn cancel_child_agent(&mut self, _agent_id: &str) -> bool {
        false
    }

    /// 进程内正在跑的后台子 Agent 数（`task background` 的并发上限用）。
    fn background_subagents_live(&self) -> u32 {
        0
    }

    /// `task wait` 等到后台子 Agent 的完成结算（宿主实现；超时返回 `None`）。
    fn wait_background_completion(
        &mut self,
        _summary: &meow_session::SubagentSummary,
        _timeout_ms: u64,
    ) -> Option<BackgroundCompletion> {
        None
    }

    /// 排空子 Agent 运行期间用户插话的消息（子宿主实现；根宿主恒空）。
    fn take_steer_messages(&mut self) -> Vec<SubagentSteer> {
        Vec::new()
    }

    /// 插话已注入子 Agent 上下文：发 `subagent_steer_delivered`。
    fn steer_delivered(&mut self, _steer: &SubagentSteer) {}

    /// 子 Agent 结束前没来得及注入的插话：发 `subagent_steer_dropped`。
    fn steer_dropped(&mut self, _steer: &SubagentSteer, _reason: meow_events::SteerDropReason) {}

    /// 按 `agent_type` 装配子 Agent 的提示词 / 工具 / provider / 审批模式。
    fn subagent_role_config(&self, _agent_type: &str) -> Option<SubagentRoleConfig> {
        None
    }

    /// `task` 入参指定 provider：按 id 解析出完整的 provider 配置（找不到/停用返回 None）。
    fn resolve_subagent_provider(&self, _provider_id: &str) -> Option<Value> {
        None
    }

    /// 建子会话文件。宿主可注入脚本化时钟 / id 供契约测试逐字节回放。
    fn create_subagent_store(
        &mut self,
        path: &Path,
        cwd: &str,
        options: &CreateOptions,
    ) -> Result<SessionStore, String> {
        SessionStore::create(path, cwd, options).map_err(|error| error.to_string())
    }

    /// 打开已有的子会话（`task mode="resume"` / `wait` 读转录）：宿主可注入脚本化时钟 / id。
    fn load_subagent_store(&mut self, path: &Path) -> Result<SessionStore, String> {
        SessionStore::load(path).map_err(|error| error.to_string())
    }

    /// 恢复子会话里上次没闭合的回合（Node 的 `child.switchSession` → `recoverSession`）。
    ///
    /// 必须在续聊之前跑：半截回合不收尾，新 `turn_start` 会接在旧回合后面，历史也不合法。
    fn recover_subagent_store(
        &mut self,
        store: &mut SessionStore,
    ) -> Result<crate::resume::RecoveryResult, meow_session::SessionError> {
        crate::resume::recover_session(store, &mut meow_session::RandomIds::default())
    }

    /// 上一次请求的前缀基线（`runtime.ts` 的 `providerRequestMeta`）：跨回合的缓存诊断靠它。
    ///
    /// 回合内的连续请求由 [`crate::context_hook::TurnGovernance`] 自己记；只有「上一回合的
    /// 最后一次请求」需要宿主把它带过来。缺省 `None` = 每个回合的第一条请求按「首次请求」判。
    fn prefix_baseline(
        &self,
        _session_id: &str,
        _provider_id: &str,
    ) -> Option<crate::context_hook::PrefixBaseline> {
        None
    }

    /// 记录本次请求的前缀基线，供下一回合比对（缺省丢弃）。
    fn store_prefix_baseline(
        &mut self,
        _session_id: &str,
        _provider_id: &str,
        _baseline: crate::context_hook::PrefixBaseline,
    ) {
    }

    /// 前缀诊断的墙钟（`Date.now()` 的毫秒值）；`None` = 不算空闲时长（`idleMs` 恒 0）。
    ///
    /// 单独一个钩子而不是复用 [`Self::now_ms`]：回合循环的取时刻顺序已被契约测试钉死，
    /// 诊断多取一次会改掉 `responseMs` / `durationMs` 的口径。
    fn prefix_clock_ms(&self) -> Option<f64> {
        None
    }

    /// 一次性取走后台上预热好的压缩摘要（`takeReadyWarmup`）：
    /// `None` = 没预热 / 还在生成 / 已消费。命中即按 stage 3 采用，不再花摘要请求。
    fn take_ready_warmup(
        &mut self,
        _session_id: &str,
    ) -> Option<crate::compaction_hook::WarmupCompaction> {
        None
    }

    /// 预热闸门（`maybeStartCompactionWarmup` 的判定与状态推进）；缺省 = 本宿主不做预热。
    fn warmup_gate(
        &mut self,
        _input: &crate::compaction_hook::WarmupGateInput,
    ) -> crate::compaction_hook::WarmupDecision {
        crate::compaction_hook::WarmupDecision::Skip(
            crate::compaction_hook::WarmupSkip::Unsupported,
        )
    }

    /// 槽位置为 running（`this.warmupCompaction = warmup`）。
    fn warmup_begin(&mut self, _slot: crate::compaction_hook::WarmupSlot) {}

    /// 摘要生成成功（槽位 ready、失败计数清零）。
    fn warmup_ready(&mut self, _summary: String) {}

    /// 摘要生成失败（槽位 failed、失败计数 + 1，连续两次进冷却）。
    fn warmup_failed(&mut self) {}

    /// 取消并丢弃后台预热（`cancelWarmupCompaction`）。
    fn warmup_cancel(&mut self) {}

    /// `commitCompaction` 的 `this.lastCompactionAt = Date.now()`（rapid-refill 的基准）。
    fn note_compaction(&mut self, _now_ms: f64) {}

    /// `commitCompaction` 建立压缩质量观测基线（`this.compactionQuality = {...}`）。
    fn set_compaction_quality(
        &mut self,
        _compaction_id: &str,
        _paths: Vec<String>,
        _window_turns: u8,
    ) {
    }

    /// 读取成功后登记「压缩后又读了压缩前碰过的文件」（`noteReread`）。
    fn note_compaction_reread(&mut self, _cwd: &str, _target: &str) {}

    /// 回合末推进观测窗口；归零返回待落盘报告（`tickCompactionQuality`）。
    fn tick_compaction_quality(
        &mut self,
    ) -> Option<crate::compaction_hook::CompactionQualityReport> {
        None
    }

    /// `this.auxProvider()`：辅助模型（标题 / 摘要 / 纪要都走它），`None` = 跟随主模型。
    fn aux_provider(&self) -> Option<Value> {
        None
    }

    /// 本地压缩的健康状态（`localCompactionFailures` / `compactionCooldownUntil`）。
    fn compaction_health(&self) -> crate::compaction_hook::CompactionHealth {
        crate::compaction_hook::CompactionHealth::default()
    }

    /// 记一次本地压缩的结果（成功清零、失败计数并在连续两次后进入冷却）。
    fn record_compaction(&mut self, _succeeded: bool) {}

    /// 溢出降级梯子的前两档（`escalateOnOverflow` 的 `stage < 1` 分支）：投影 + 抽尾。
    ///
    /// 缺省实现用一次性 locator 表；宿主可以覆盖以跨回合保住 `shrinkSpills`。
    fn lighten_on_overflow(
        &mut self,
        _messages: &[Value],
        _stage: u8,
        _protocol: &str,
    ) -> Option<crate::escalation::Escalation> {
        None
    }

    /// 把旧工具输出落盘到 `.meowcode/tool-output/`（`persistToolOutput`），返回相对路径。
    ///
    /// `None` = 宿主不支持落盘（子 Agent / 测试宿主）：抽尾仍然生效，只是摘录里不带 locator。
    fn spill_tool_output(&mut self, _tool: &str, _content: &str) -> Option<String> {
        None
    }

    /// 重连等待（`agent-loop.ts:211` 的 `waitForReconnect`）：缺省立即返回，
    /// 宿主可注入真实退避（生产路径用 `tokio::time::sleep`）。
    fn wait_for_reconnect<'a>(
        &'a mut self,
        _delay_ms: f64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
        Box::pin(async {})
    }

    /// 回合级 token 上限（`agent-loop.ts:247` 的 `turnBudget()`）：`None` = 不设限。
    ///
    /// 只有宿主显式下发上限才会硬停回合；轮次本身不设限（跑飞由交替循环检测兜底）。
    fn turn_budget(&self) -> Option<f64> {
        None
    }

    /// 治理状态（`AgentRuntime.workflow`）：`None` = 本宿主没有治理层。
    ///
    /// 只有根 runtime 会注册治理（子 Agent 的 `createSubagentRuntime` 不注册 hooks），
    /// 所以 [`SubagentHost`] 始终返回 `None`：子回合不受 admit 门禁约束。
    fn governance(&mut self) -> Option<&mut crate::governance::Governance> {
        None
    }
}

/// 执行一个回合。
pub async fn run_turn(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    runner: &dyn ToolRunner,
    plan: &TurnPlan,
) -> TurnOutcome {
    let mut state = TurnState {
        started_at: host.now_ms(),
        loop_started_at: 0.0,
        totals: Totals::default(),
        tool_calls: 0,
        governance: TurnGovernance::new(
            plan.session_id.clone(),
            provider_field(&plan.provider, "id"),
        ),
        // `session.effectiveMessages` 的条数：system 之外已落盘的消息。回合起点 = 预置历史 + 本轮 user
        session_messages: plan
            .messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) != Some("system"))
            .count()
            + 1,
        last_speed: None,
        first_delta_at: None,
        round_first_delta_at: None,
        files: Vec::new(),
        partial_round: 0,
        partial: None,
        checkpoint_id: None,
        thinking_started_at: None,
        thinking_ms: None,
        escalation: 0,
        pending_round: None,
        plan: crate::plan_freshness::PlanFreshness::default(),
        plan_gate_blocked: false,
        turn_stop_blocks: 0,
    };

    // 输出上限恢复（`agent-loop.ts:267-270`）：首次撞限把后续请求抬到 64k，
    // 之后最多自动续写 3 次；续写段不单独 finalize，攒到本回合最后一次 message_complete，
    // 避免 UI 裂成两个气泡。
    let mut output_limit_escalated = false;
    let mut output_limit_recoveries: u32 = 0;
    let mut carried_content = String::new();
    let mut carried_reasoning = String::new();

    // 循环护栏（`agent-loop.ts:265`）：预算按回合累计，循环判重按会话。
    let mut budget = crate::guards::TurnBudget::new(host.turn_budget());
    let mut loop_guard = crate::guards::LoopGuard::new();
    // 每回合开始时清空循环检测状态：跨回合的相同调用不算循环。
    loop_guard.reset(&plan.session_id);

    // `task` 的准入状态按 runtime 计：根 runtime 从档位配置起步，子 runtime 由父级扣减。
    let task_config = host.task_config();
    // 计划新鲜度只服务根回合：side（task_config=None）与子 Agent（depth>0）的清单
    // 不对用户展示，提醒/收尾闸没有必要。
    let plan_hints = task_config.as_ref().is_some_and(|config| config.depth == 0);
    let chat_mode = host.chat_mode().to_owned();
    let mut task_state = task_config.as_ref().map(|config| TaskState {
        profile_name: config.profile_name.clone(),
        max_foreground: config.max_foreground,
        live_foreground: 0,
        live_background: host.background_subagents_live(),
        starting: 0,
        started_this_turn: 0,
        budget: config.budget,
        task_tool_enabled: config.depth < config.max_depth && config.budget > 0,
        allowed_roles: config.allowed_roles.clone(),
    });

    // ---- 回合开始：checkpoint → turn_start → 用户消息 → 事件 ----
    let checkpoint = match log.checkpoint(&plan.turn_id, &plan.text) {
        Ok(checkpoint) => checkpoint,
        Err(error) => {
            return fail(host, log, plan, &mut state, error.to_string());
        }
    };
    state.checkpoint_id = Some(checkpoint.id.clone());
    let turn_start = TurnStartInput {
        turn_id: &plan.turn_id,
        // `queueId` 与 `text` 二选一（Node 的 `appendTurnStart` 展开）
        text: if plan.queue_id.is_some() {
            None
        } else {
            Some(plan.text.as_str())
        },
        queued_id: plan.queue_id.as_deref(),
        provider_id: plan
            .provider
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        model: plan
            .provider
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        approval_mode: &plan.approval_mode,
    };
    if let Err(error) = log.turn_start(&turn_start) {
        return fail(host, log, plan, &mut state, error.to_string());
    }
    if let Err(error) = log.user_message_with(&plan.text, &plan.images, &plan.documents) {
        return fail(host, log, plan, &mut state, error.to_string());
    }
    if let Err(error) = log.flush() {
        return fail(host, log, plan, &mut state, error.to_string());
    }

    // 新回合边界：归档全绿清单 + 回填当前计划快照（`runtime.ts` 的
    // retireFinishedPlan / ensurePlanContext）。注记在本回合消息尾部再补一份，
    // 因为 Rust 的 history_messages 不投影 context_note。
    let plan_start_notes = turn_start_plan_notes(host, log, plan);

    // 排队项轮到时带 `queuedId`（Node `runtime.ts:3785`）：前端据此把排队项移出队列、
    // 把乐观消息/气泡落进时间线。缺了它，排队消息永远不会进入对话，还会留下一条
    // 「已开始执行」的幽灵排队项。
    host.emit(events::message_start(
        &plan.session_id,
        &plan.text,
        plan.queue_id.as_deref(),
    ));
    host.emit(events::checkpoint_created(
        &plan.session_id,
        &checkpoint.id,
        &plan.turn_id,
        checkpoint.has_snapshot,
        checkpoint.label.as_deref(),
    ));

    let mut messages = plan.messages.clone();
    messages.push(user_message(plan));
    for note in plan_start_notes {
        messages.push(json!({ "role": "user", "content": note }));
    }
    // 回合首请求的 frontier（`runtime.ts:4802-4806` 的 `initialMessages`）：
    // 上一回合留下的活跃 run 要在第一条请求尾部提醒一次。ephemeral，不落会话。
    if let Some(governance) = host.governance() {
        if governance.applies() {
            if let Some(frontier) = governance.frontier() {
                messages.push(json!({
                    "role": "user",
                    "content": governance::frontier_message(&frontier),
                }));
            }
        }
    }

    // `runAgentLoop` 的起点（metrics 的 responseMs 以它为基准，不是 prompt 起点）
    state.loop_started_at = host.now_ms();
    let mut turn_provider = plan.provider.clone();
    let mut model = plan
        .provider
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // 故障转移：每个 provider 只试一次，整回合最多 45s 墙钟预算（↔ `FAILOVER_WALL_CLOCK_MS`）。
    let failover_started = std::time::Instant::now();
    let mut tried_provider_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let initial_provider_id = provider_field(&plan.provider, "id");
    if !initial_provider_id.is_empty() {
        tried_provider_ids.insert(initial_provider_id.to_owned());
    }

    // 工具 schema 每轮都随请求发送：估算与请求必须看到同一份快照（`roundTools`）。
    let tool_tokens =
        meow_context::estimate_tool_definitions_tokens(&Value::Array(plan.tools.clone()));
    // 压缩重建消息时按 `this.systemMessages()` 取 system（循环里的 messages 可能被裁过）
    let system_messages: Vec<Value> = plan
        .messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
        .cloned()
        .collect();

    // ---- 轮次循环 ----
    'round: loop {
        // 回合级预算：只有宿主显式下发的 token 上限会硬停（`agent-loop.ts:317-322`）。
        if let Some(note) = budget.begin_round() {
            return fail(host, log, plan, &mut state, note.to_owned());
        }
        // onRoundStart：上一轮的检查点收掉，开一个新的
        start_partial_round(log, &mut state, &plan.turn_id);
        if host.hooks_enabled() {
            let _ = host.run_hook(
                "assistant_message_start",
                json!({
                    "hook": "assistant_message_start",
                    "sessionId": plan.session_id,
                    "turnId": plan.turn_id,
                }),
            );
        }
        // 与 Node 同点取时：契约测试的时钟按调用次数排队，不能省
        let _round_started_at = host.now_ms();
        // `agent-loop.ts:377`：每轮重新等首个增量；速度的分母是它而不是请求发出时刻
        state.round_first_delta_at = None;
        // 溢出误判护栏的输入基准（`agent-loop.ts:335`）：裁剪前的全量估算。
        // 裁剪 / 收缩之后看起来很小，不代表真实输入小 —— 真实溢出恰恰常发生在
        // 「裁剪救不动」的会话里。
        let overflow_baseline = meow_context::estimate_messages_tokens(
            &meow_context::messages::repair_tool_pairs(&messages),
        ) + tool_tokens;
        // 轮首治理（`agent-loop.ts:321-360`）：修配对 → 输出预算 → 裁剪 → 再钳制。
        // 裁剪后的列表就是本轮**实际发送**的字节，也是后续轮次继续追加的基底
        // （Node 里 `messages = trimMessages(...)` 直接改写循环变量）。
        // 撞过输出上限之后，本回合后续请求都抬到 64k（仍受上下文窗口 clamp，
        // `agent-loop.ts:342-345`）。
        let round_provider = if output_limit_escalated {
            escalated_provider(&turn_provider)
        } else {
            turn_provider.clone()
        };
        let prepared = match context_hook::prepare_request(
            &round_provider,
            &messages,
            &plan.tools,
            state.governance.usage_anchor(),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                // 与 Node 同口径：裁完仍放不下是**入口拒绝**（`PromptTooLargeError`），
                // 压缩救不了当前 user 回合 —— 压缩只在请求真的被服务商判成溢出之后发生
                // （见下面 `stream_model` 的 Err 分支）。
                return fail(host, log, plan, &mut state, error.to_string());
            }
        };
        messages = prepared.messages;
        // 插件 hook：before_provider_request（语义层改写，三套协议共用这一处）
        let mut request_tools = plan.tools.clone();
        let mut request_provider = prepared.provider;
        let tool_names: Vec<Value> = request_tools
            .iter()
            .filter_map(|tool| {
                tool.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(Value::from)
            })
            .collect();
        if let Some(hook) = host.run_hook(
            "before_provider_request",
            serde_json::json!({
                "hook": "before_provider_request",
                "sessionId": plan.session_id,
                "providerId": request_provider.get("id").cloned().unwrap_or(Value::Null),
                "model": request_provider.get("model").cloned().unwrap_or(Value::Null),
                "protocol": request_provider.get("protocol").and_then(Value::as_str).unwrap_or("openai-chat-completions"),
                "messages": messages,
                "toolNames": tool_names,
            }),
        ) {
            if let Some(rewritten) = hook.get("messages") {
                messages = rewritten.as_array().cloned().unwrap_or(messages);
            }
            if let Some(rewritten) = hook.get("tools").and_then(Value::as_array) {
                request_tools = rewritten.clone();
            }
            if let Some(extra) = hook.get("extraBody")
                && let (Some(provider), Some(extra)) =
                    (request_provider.as_object_mut(), extra.as_object())
            {
                let mut merged = provider
                    .get("extraBody")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (key, value) in extra {
                    merged.insert(key.clone(), value.clone());
                }
                provider.insert("extraBody".to_owned(), Value::Object(merged));
            }
        }
        let protocol = Protocol::parse(request_provider.get("protocol").and_then(Value::as_str));
        // 上下文占用快照（`context_status` 工具）：每轮请求前按真实锚点 + 估算算一次。
        {
            let anchor = state.governance.usage_anchor().copied();
            let tool_tokens = estimate_tool_definitions_tokens(&Value::Array(plan.tools.clone()));
            let context_window = round_provider
                .get("contextWindow")
                .and_then(Value::as_f64)
                .filter(|window| window.is_finite() && *window != 0.0);
            let mut system_tokens = 0.0;
            let mut message_tokens = 0.0;
            for message in &messages {
                let tokens = estimate_messages_tokens(std::slice::from_ref(message));
                if message.get("role").and_then(Value::as_str) == Some("system") {
                    system_tokens += tokens;
                } else {
                    message_tokens += tokens;
                }
            }
            let used_tokens =
                estimate_request_input_tokens(&messages, anchor.as_ref(), tool_tokens);
            host.note_context_usage(ContextUsageSnapshot {
                used_tokens,
                context_window,
                source_usage: anchor.is_some(),
                system_tokens,
                tool_tokens,
                message_tokens,
            });
        }
        // 请求前置记录（`runtime.ts:4970` → `noteRequestStart`）：实际发送的 tools + system 指纹
        let provider_id = provider_field(&request_provider, "id");
        let baseline = state.governance.begin_request(
            &request_provider,
            &messages,
            &request_tools,
            host.prefix_baseline(&plan.session_id, provider_id),
            host.prefix_clock_ms(),
        );
        host.store_prefix_baseline(&plan.session_id, provider_id, baseline);
        let request = build_stream_request(
            &request_provider,
            &messages,
            &request_tools,
            &BuildOptions::default(),
        );

        // 断流重连（`agent-loop.ts:368-446`）：每次尝试都重新判定安全边界 —— 出过字或
        // 工具已经开始执行就不自动重连（重发会重复输出 / 重复副作用）。每次尝试是一个新的
        // `stream()`：新 roundId、新采集器、新事件缓冲，上一轮没等到 `recordUsage` 的样本
        // 先撤回（溢出失败那一轮没有 usage，重发前必须把它标掉）。
        let mut reconnect_attempts = 0usize;
        // 自动重连的总预算：退避 + 重试超时累计超过该时长就结束本回合，不再无限等。
        let mut reconnect_since: Option<std::time::Instant> = None;
        let (round_id, outcome, early) = 'attempt: loop {
            let attempt_id = host.next_uuid();
            // 有 tool_call hook 时不能流中提前执行：流中启动发生在分派前，hook 无法拦截
            // （`runtime.ts:5667`）。
            let mut collector = FrameCollector::new(
                &plan.session_id,
                protocol,
                &attempt_id,
                &plan.turn_id,
                !host.has_hooks("tool_call"),
            );
            let mut buffered: Vec<MeowEvent> = Vec::new();
            // 流中提前闭合的只读调用：参数一闭合就落 `tool_call_started`（Node 的 midstreamToolExec）
            let mut early: Vec<ToolCallInput> = Vec::new();
            let mut write_error: Option<String> = None;
            if let Some(previous) = state.pending_round.take() {
                host.emit(compaction_hook::retracted_usage_event(
                    &plan.session_id,
                    &previous,
                ));
            }
            state.pending_round = Some(attempt_id.clone());
            let live = host.live_events();
            // 用户「停止」要能打断正在进行的流：把宿主的中止信号接到传输层
            let cancel = host.cancel_token();
            let mut send_options = SendOptions {
                cancel: cancel.as_ref(),
                ..SendOptions::default()
            };
            // 重试不再沿用首次请求的 300s 空等预算：失败要能尽快收尾。
            if reconnect_attempts > 0 {
                send_options.sse.first_token_timeout_ms =
                    send_options.sse.first_token_timeout_ms.min(90_000);
                send_options.sse.idle_timeout_ms = send_options.sse.idle_timeout_ms.min(120_000);
                if send_options.sse.no_progress_timeout_ms > 0 {
                    send_options.sse.no_progress_timeout_ms =
                        send_options.sse.no_progress_timeout_ms.min(120_000);
                }
            }
            let result = {
                let client = host.client();
                let clock: &dyn TurnHost = &*host;
                let turn_state: &mut TurnState = &mut state;
                client
                    .stream_model(&request, protocol, false, &send_options, &mut |data| {
                        let progressed = collector.on_frame(
                            data,
                            &mut buffered,
                            log,
                            &mut early,
                            &mut write_error,
                            clock,
                            turn_state,
                        );
                        // 实时出口：每帧处理完立刻发，界面才看得见「逐字」流式
                        if let Some(sink) = live.as_ref() {
                            for event in buffered.drain(..) {
                                sink(event);
                            }
                        }
                        progressed
                    })
                    .await
            };

            // 没有实时出口（契约测试 / 测试宿主）时收齐后统一发
            for event in buffered {
                host.emit(event);
            }
            if let Some(message) = write_error {
                return fail(host, log, plan, &mut state, message);
            }

            match result {
                Ok(outcome) => {
                    if reconnect_attempts > 0 {
                        host.emit(events::reconnect(
                            &plan.session_id,
                            meow_events::ReconnectPhase::Recovered,
                            (reconnect_attempts + 1) as f64,
                            MAX_RECONNECT_ATTEMPTS as f64,
                            None,
                            None,
                        ));
                    }
                    break 'attempt (attempt_id, outcome, early);
                }
                Err(error) => {
                    // 用户停止不是错误：中止态收尾（Node：status "aborted"、不发 error 事件）
                    if matches!(error, meow_providers::net::NetError::Aborted) || host.aborted() {
                        return abort(host, log, plan, &mut state);
                    }
                    // 仿 Claude Code 的 max_output_tokens 恢复：上游把「思考吃满 8k、
                    // 正文为空」当错误返回时，第一次静默把本回合输出上限抬到 64k 重发；
                    // 仍然失败则追加最多 3 次 “Resume directly” 续写提示。
                    if !compaction_hook::is_context_overflow(&error)
                        && is_empty_reasoning_output_limit(&error)
                    {
                        if !output_limit_escalated {
                            output_limit_escalated = true;
                            continue 'round;
                        }
                        match recover_output_limit(
                            log,
                            &mut messages,
                            &mut output_limit_escalated,
                            &mut output_limit_recoveries,
                        ) {
                            Ok(true) => continue 'round,
                            Ok(false) => {
                                return fail(
                                    host,
                                    log,
                                    plan,
                                    &mut state,
                                    OUTPUT_LIMIT_EMPTY_NOTE.to_owned(),
                                );
                            }
                            Err(message) => return fail(host, log, plan, &mut state, message),
                        }
                    }
                    let within_budget = reconnect_since
                        .is_none_or(|since| since.elapsed() < std::time::Duration::from_secs(120));
                    let can_retry = reconnect_attempts < RECONNECT_DELAYS_MS.len()
                        && within_budget
                        && !collector.saw_output
                        && early.is_empty()
                        && !host.aborted()
                        && !compaction_hook::is_context_overflow(&error)
                        && is_reconnectable_stream_error(&error);
                    if can_retry {
                        if reconnect_since.is_none() {
                            reconnect_since = Some(std::time::Instant::now());
                        }
                        let delay_ms = RECONNECT_DELAYS_MS[reconnect_attempts];
                        reconnect_attempts += 1;
                        host.emit(events::reconnect(
                            &plan.session_id,
                            meow_events::ReconnectPhase::Started,
                            (reconnect_attempts + 1) as f64,
                            MAX_RECONNECT_ATTEMPTS as f64,
                            Some(delay_ms),
                            Some(&error.to_string()),
                        ));
                        host.wait_for_reconnect(delay_ms).await;
                        if host.aborted() {
                            return abort(host, log, plan, &mut state);
                        }
                        continue 'attempt;
                    }
                    if reconnect_attempts > 0 {
                        host.emit(events::reconnect(
                            &plan.session_id,
                            meow_events::ReconnectPhase::Stopped,
                            (reconnect_attempts + 1) as f64,
                            MAX_RECONNECT_ATTEMPTS as f64,
                            None,
                            None,
                        ));
                    }
                    // 2) 可重试的服务商故障（超时 / 429 / 5xx）：切到 fallback 链下一跳
                    //    （`agent-loop.ts:475-484`）；每跳只发一次请求，档位归零。
                    if !compaction_hook::is_context_overflow(&error)
                        && let Some(reason) = failover_reason(&error)
                        && failover_started.elapsed()
                            < std::time::Duration::from_millis(FAILOVER_WALL_CLOCK_MS)
                    {
                        let current_id = provider_field(&turn_provider, "id").to_owned();
                        if let Some(next) =
                            host.fallback_candidates(&current_id)
                                .into_iter()
                                .find(|candidate| {
                                    let id = provider_field(candidate, "id");
                                    !id.is_empty() && !tried_provider_ids.contains(id)
                                })
                        {
                            let from_id = current_id.clone();
                            let from_model = provider_field(&turn_provider, "model").to_owned();
                            let next_id = provider_field(&next, "id").to_owned();
                            let next_model = provider_field(&next, "model").to_owned();
                            tried_provider_ids.insert(next_id.clone());
                            turn_provider = next.clone();
                            model = next_model.clone();
                            state.escalation = 0;
                            // 换端点等于换缓存分片：用量锚点失效（Node `usageAnchor = null`）。
                            state.governance.clear_usage_anchor();
                            host.emit(MeowEvent::new(meow_events::EventPayload::ProviderSwitched(
                                meow_events::ProviderSwitched {
                                    session_id: plan.session_id.clone(),
                                    from: from_id.clone(),
                                    to: next_id.clone(),
                                    reason: reason.to_owned(),
                                },
                            )));
                            if host.hooks_enabled() {
                                let _ = host.run_hook(
                                    "model_switch",
                                    json!({
                                        "hook": "model_switch",
                                        "sessionId": plan.session_id,
                                        "from": { "providerId": from_id, "model": from_model },
                                        "to": { "providerId": next_id, "model": next_model },
                                        "source": "fallback",
                                    }),
                                );
                            }
                            continue 'round;
                        }
                    }
                    // 上下文溢出优先：换服务商解决不了上下文太长，先压缩再重发
                    // （`agent-loop.ts:455-478`）。其余错误照旧收尾。
                    if !compaction_hook::is_context_overflow(&error) || state.escalation >= 3 {
                        return fail(host, log, plan, &mut state, error.to_string());
                    }
                    // 第 0 档（`escalateOnOverflow` 的 `takeReadyWarmup`）：后台已经生成好的摘要
                    // 直接采用，零等待、不再花摘要请求。
                    if let Some(warmup) = host.take_ready_warmup(&plan.session_id) {
                        let entries = log.store().entries().to_vec();
                        let keep = compaction_hook::effective_messages(&entries)
                            .len()
                            .saturating_sub(warmup.prefix_length);
                        let request = compaction_hook::CompactionRequest {
                            session_id: &plan.session_id,
                            turn_id: Some(&plan.turn_id),
                            provider: &turn_provider,
                            tools: &plan.tools,
                            system_messages: &system_messages,
                            messages: &messages,
                            reason: "overflow",
                            allow_emergency: true,
                        };
                        let compaction_id = host.next_uuid();
                        let mut started = JsObject::new();
                        started.set("compactionId", JsValue::from(compaction_id.as_str()));
                        started.set("turnId", JsValue::from(plan.turn_id.as_str()));
                        started.set("reason", JsValue::from("overflow"));
                        if let Err(error) = log
                            .store_mut()
                            .append_compaction_started(&JsValue::object(started))
                        {
                            return fail(host, log, plan, &mut state, error.to_string());
                        }
                        let _ = log.flush();
                        host.emit(compaction_hook::started_event(&plan.session_id));
                        if host.hooks_enabled() {
                            let _ = host.run_hook(
                                "compaction_start",
                                json!({
                                    "hook": "compaction_start",
                                    "sessionId": plan.session_id,
                                    "compactionId": compaction_id,
                                    "reason": "warmup",
                                    "messageCount": keep + warmup.prefix_length,
                                }),
                            );
                        }
                        match compaction_hook::commit(
                            host,
                            log,
                            &request,
                            &compaction_id,
                            &warmup.summary,
                            keep,
                        ) {
                            Ok(rebuilt) => {
                                state.escalation = 3;
                                state.governance.clear_usage_anchor();
                                state.session_messages =
                                    compaction_hook::effective_messages(log.store().entries())
                                        .len();
                                budget.rebase(
                                    meow_context::estimate_messages_tokens(&rebuilt) + tool_tokens,
                                );
                                messages = rebuilt;
                                continue 'round;
                            }
                            Err(message) => {
                                return fail(host, log, plan, &mut state, message);
                            }
                        }
                    }
                    // 第 0.5 / 1 档（`escalateOnOverflow` 的 `stage < 1` 分支）：投影与抽尾都不花
                    // 模型调用，先把它们试掉；都没东西可改再走全量压缩。
                    if state.escalation < 1 {
                        // 与 Node 的缺省一致：没有 `protocol` 字段就是 chat completions。
                        let raw_protocol = provider_field(&turn_provider, "protocol");
                        let protocol = if raw_protocol.is_empty() {
                            "openai-chat-completions"
                        } else {
                            raw_protocol
                        };
                        let outcome = host
                            .lighten_on_overflow(&messages, state.escalation, protocol)
                            .or_else(|| {
                                crate::escalation::lighten(
                                    host,
                                    &messages,
                                    state.escalation,
                                    protocol,
                                    &mut std::collections::HashMap::new(),
                                )
                            });
                        if let Some(outcome) = outcome {
                            state.escalation = outcome.stage;
                            messages = outcome.messages;
                            continue 'round;
                        }
                    }
                    // 第 2 档：工具纪要（会花一次辅助模型调用）。失败不打断回合，继续走全量压缩。
                    if let Some(outcome) =
                        crate::escalation::digest(host, log, &turn_provider, &messages).await
                    {
                        state.escalation = outcome.stage;
                        // 纪要改变了后续请求的组成，真实用量锚点随之失效。
                        state.governance.clear_usage_anchor();
                        messages = outcome.messages;
                        continue 'round;
                    }
                    // 误判护栏：声明了窗口但输入远小于窗口时，「溢出」多半是参数被拒的
                    // 措辞撞上了关键词 —— 压缩救不了还白丢历史，直接把真实错误抛出去。
                    let declared_window = turn_provider
                        .get("contextWindow")
                        .map(meow_context::js::to_number)
                        .unwrap_or(0.0);
                    if declared_window > 0.0
                        && overflow_baseline.max(meow_context::estimate_messages_tokens(&messages))
                            < compaction_hook::overflow_floor(declared_window)
                    {
                        return fail(host, log, plan, &mut state, error.to_string());
                    }
                    match compaction_hook::perform(
                        host,
                        log,
                        compaction_hook::CompactionRequest {
                            session_id: &plan.session_id,
                            turn_id: Some(&plan.turn_id),
                            provider: &turn_provider,
                            tools: &plan.tools,
                            system_messages: &system_messages,
                            messages: &messages,
                            reason: "overflow",
                            allow_emergency: true,
                        },
                    )
                    .await
                    {
                        Ok(rebuilt) => {
                            // 压缩把历史折叠了：档位到顶，重发这一轮不再压缩。
                            // 压缩前的真实用量已不代表当前上下文，回退到估算
                            // （`commitCompaction` 的 `this.usageAnchor = null`）：
                            // 锚点输入 0 在 `estimateRequestInputTokens` 里就是「不可用」。
                            state.escalation = 3;
                            state.governance.clear_usage_anchor();
                            // 锚点的 `messageCount` 数的是有效消息数（`session.effectiveMessages`），
                            // 压缩点把条目折叠成摘要 + 保留段 + 衔接语，计数必须跟着重置。
                            state.session_messages =
                                compaction_hook::effective_messages(log.store().entries()).len();
                            // 预算回血（`agent-loop.ts:475`）：账降到压缩后的上下文规模，只降不升。
                            budget.rebase(
                                meow_context::estimate_messages_tokens(&rebuilt) + tool_tokens,
                            );
                            messages = rebuilt;
                            continue 'round;
                        }
                        Err(message) => return fail(host, log, plan, &mut state, message),
                    }
                }
            }
        };

        let all_calls: Vec<ToolCallInput> = outcome
            .message
            .tool_calls
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|call| ToolCallInput {
                id: call.id.clone(),
                name: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
            })
            .collect();

        // 只读工具在流中就已经启动（`startEarlyToolRun`）：事件顺序是
        // 「实时用量 → tool_started → tool_output/finished → 最终用量」。
        let mut tool_results: Vec<(ToolCallInput, crate::tools::ToolOutcome)> = Vec::new();
        if !early.is_empty() {
            for call in &early {
                host.emit(events::tool_started(
                    &plan.session_id,
                    &call.id,
                    &call.name,
                    parse_arguments(&call.arguments),
                ));
            }
            // 循环硬阻断（`runtime.ts:5851`）：同参同输出累计 8 次之后不再执行；
            // 流中提前启动的只读调用同样受约束（事件与普通工具同形）。
            let mut runnable: Vec<ToolCallInput> = Vec::new();
            let mut blocked: Vec<(ToolCallInput, String)> = Vec::new();
            for call in early.iter().cloned() {
                match loop_guard.block_notice(
                    &plan.session_id,
                    &call.name,
                    &parse_arguments(&call.arguments),
                ) {
                    Some(notice) => blocked.push((call, notice)),
                    None => runnable.push(call),
                }
            }
            for (call, notice) in blocked {
                host.emit(events::tool_output(
                    &plan.session_id,
                    &call.id,
                    &notice,
                    false,
                ));
                host.emit(events::tool_finished(&plan.session_id, &call.id, false));
                tool_results.push((call, crate::tools::ToolOutcome::text(notice, false)));
            }
            let mut early_hook_starts: HashMap<String, (f64, Value)> = HashMap::new();
            for call in &runnable {
                let input = parse_arguments(&call.arguments);
                if let Some(started) =
                    emit_tool_execution_start(host, &plan.session_id, call, &input, true)
                {
                    early_hook_starts.insert(call.id.clone(), started);
                }
            }
            for (call, mut outcome) in tools::run_batch(runner, &runnable) {
                let input = parse_arguments(&call.arguments);
                note_compaction_reads(host, plan, &call, &input, &outcome);
                if let Some(started) = early_hook_starts.remove(&call.id) {
                    emit_tool_execution_end(
                        host,
                        &plan.session_id,
                        &call.id,
                        &call.name,
                        Some(&started),
                        &outcome.output,
                        outcome.ok,
                    );
                }
                apply_tool_result_hook(host, &plan.session_id, &call, &input, &mut outcome);
                emit_tool_output(host, &plan.session_id, &call.id, &outcome);
                host.emit(events::tool_finished(
                    &plan.session_id,
                    &call.id,
                    outcome.ok,
                ));
                tool_results.push((call, outcome));
            }
        }

        // 思考时长：有 reasoning 的轮次在落盘前结算一次（`persistAssistantMessage` 的开头）
        if outcome.message.reasoning.is_some() && state.thinking_started_at.is_some() {
            let ms = match state.thinking_ms {
                Some(ms) => ms,
                None => {
                    let ms = (host.now_ms() - state.thinking_started_at.unwrap_or(0.0)).max(0.0);
                    state.thinking_ms = Some(ms);
                    ms
                }
            };
            host.emit(meow_events::MeowEvent::new(
                meow_events::EventPayload::ThinkingComplete(meow_events::ThinkingComplete {
                    session_id: plan.session_id.clone(),
                    thinking_ms: meow_events::JsNumber::from(ms),
                }),
            ));
        }

        // 增量链（Responses）与 assistant 消息落盘
        let message = message_value(&outcome.message, state.thinking_ms);
        messages.push(message.clone());
        if let Err(error) = log.assistant_message(&to_js(&message)) {
            return fail(host, log, plan, &mut state, error.to_string());
        }
        if let Err(error) = log.flush() {
            return fail(host, log, plan, &mut state, error.to_string());
        }
        // 这一轮已完整落盘：删掉半截检查点（`persistAssistantMessage` 的最后一步）
        finish_partial_round(log, &mut state);
        if host.hooks_enabled() {
            let _ = host.run_hook(
                "assistant_message_end",
                json!({
                    "hook": "assistant_message_end",
                    "sessionId": plan.session_id,
                    "turnId": plan.turn_id,
                    "text": outcome.message.content.as_deref().unwrap_or(""),
                    "toolCallCount": all_calls.len(),
                }),
            );
        }
        // 会话又长了一条（用量锚点的 `messageCount` 按会话条数计）
        state.session_messages += 1;

        // 用量：先算本轮速度（`recordUsage` 的 meta.tokensPerSecond），再落盘、发事件。
        // 分母是「本轮首个增量 → 现在」（decode 段），与 `agent-loop.ts:500-510` 同口径；
        // 没有正文 / 思考增量的纯工具轮不算速度（Node 的 roundStartedAt 为 null 同样跳过）。
        let mut round_speed: Option<f64> = None;
        let round_first_delta = state.round_first_delta_at;
        if let Some(usage) = outcome.usage.as_ref() {
            // 预算记账（`agent-loop.ts:506`）：输入 + 输出，缓存命中按计费当量折算。
            budget.record_usage(Some(crate::guards::TokenUsage::new(
                f64::from(usage.input_tokens.unwrap_or(0)),
                f64::from(usage.output_tokens.unwrap_or(0)),
                f64::from(usage.cache_read_tokens.unwrap_or(0)),
            )));
            let output = usage.output_tokens.unwrap_or(0);
            if let Some(first_delta) = round_first_delta.filter(|_| output > 0) {
                let seconds = (host.now_ms() - first_delta) / 1000.0;
                if seconds >= 0.05 {
                    round_speed = Some(output as f64 / seconds);
                }
            }
        }
        if let Some(speed) = round_speed {
            state.last_speed = Some(speed);
        }
        if let Some(usage) = outcome.usage.as_ref() {
            let usage_entry =
                usage_entry_value(usage, &round_id, &plan.turn_id, &turn_provider, round_speed);
            if let Err(error) = log.usage(&usage_entry) {
                return fail(host, log, plan, &mut state, error.to_string());
            }
            state.totals.add(usage);
            // 缓存诊断（`recordUsage` 的 `classifyCache` 段）：前缀快照 + 真实用量 →
            // 状态 / 原因。没有 `inputTokens` 的网关不进诊断（Node 的条件同款），
            // 此时事件里连 `cacheState` 都不带。
            let verdict = state.governance.diagnose(&request_provider, usage);
            let (verdict_state, reason) = match verdict {
                Some((state_, reason)) => (Some(cache_state(state_)), reason),
                None => (None, None),
            };
            host.emit(events::usage_final(
                &plan.session_id,
                &round_id,
                &model,
                usage,
                verdict_state,
                reason.as_deref(),
            ));
            // 用量锚点：服务商报的输入 token + 它覆盖到的会话消息条数（`session.effectiveMessages`）。
            // 之后新增的 assistant / tool 由 `estimateRequestInputTokens` 单独补算。
            if let Some(input) = usage.input_tokens.filter(|input| *input > 0) {
                state
                    .governance
                    .set_usage_anchor(f64::from(input), state.session_messages as f64);
            }
            // 这一轮已经结算：下一轮不再撤回它
            // （`recordUsage` 末尾的 `pendingUsageRoundId = null`）
            state.pending_round = None;
            // 真实用量过阈值：后台预热压缩（`runtime.ts:5286`，codex 的 PostTurn 阶段）。
            // 与 Node 同口径：`usage.inputTokens` 为真值才判定；预热摘要走辅助 provider，
            // 生成端在 [`crate::compaction_hook::maybe_start_warmup`]。
            if usage.input_tokens.is_some_and(|input| input != 0) {
                let attempt = compaction_hook::WarmupAttempt {
                    session_id: &plan.session_id,
                    provider: &turn_provider,
                    aux_provider: host.aux_provider(),
                    tools: &plan.tools,
                    system_messages: &system_messages,
                    turn_id: Some(&plan.turn_id),
                    anchor: state.governance.usage_anchor().copied(),
                    ratio: compaction_hook::COMPACTION_WARMUP_RATIO,
                };
                let _ = compaction_hook::maybe_start_warmup(host, log, &attempt).await;
            }
        }

        let calls = all_calls;
        // 截断不是正常收尾（`agent-loop.ts:519`）：正文或工具参数可能只写了一半。
        let truncated = outcome.finish_reason.as_deref() == Some("length");

        if calls.is_empty() {
            if truncated {
                carried_content.push_str(outcome.message.content.as_deref().unwrap_or(""));
                carried_reasoning.push_str(outcome.message.reasoning.as_deref().unwrap_or(""));
                match recover_output_limit(
                    log,
                    &mut messages,
                    &mut output_limit_escalated,
                    &mut output_limit_recoveries,
                ) {
                    Ok(true) => continue,
                    Ok(false) => {
                        // 续写次数用完：把攒下的文字当作最终回复，再报错让用户决定
                        host.emit(meow_events::MeowEvent::new(
                            meow_events::EventPayload::MessageComplete(
                                meow_events::MessageComplete {
                                    session_id: plan.session_id.clone(),
                                    text: carried_content.clone(),
                                    reasoning: (!carried_reasoning.is_empty())
                                        .then(|| carried_reasoning.clone()),
                                    thinking_ms: state
                                        .thinking_ms
                                        .map(meow_events::JsNumber::from)
                                        .filter(|_| !carried_reasoning.is_empty()),
                                },
                            ),
                        ));
                        return fail(
                            host,
                            log,
                            plan,
                            &mut state,
                            OUTPUT_TRUNCATED_NOTE.to_owned(),
                        );
                    }
                    Err(message) => return fail(host, log, plan, &mut state, message),
                }
            }
            // 回合收尾闸（Stop hook）：拦截则 reason 作为 user 消息续跑，连续 3 次后强制收尾。
            let mut stop_text = carried_content.clone();
            stop_text.push_str(outcome.message.content.as_deref().unwrap_or(""));
            if let Some(verdict) = host.run_hook(
                "turn_stop",
                json!({
                    "hook": "turn_stop",
                    "sessionId": plan.session_id,
                    "turnId": plan.turn_id,
                    "stopHookActive": state.turn_stop_blocks > 0,
                    "text": stop_text,
                }),
            ) && verdict.get("block").and_then(Value::as_bool) == Some(true)
                && !host.aborted()
            {
                state.turn_stop_blocks += 1;
                if state.turn_stop_blocks > MAX_TURN_STOP_BLOCKS {
                    return fail(
                        host,
                        log,
                        plan,
                        &mut state,
                        "Stop hook kept blocking; ending the turn anyway.".to_owned(),
                    );
                }
                let reason = verdict
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or("Continue: the stop hook blocked the turn from ending.")
                    .to_owned();
                if let Err(error) = log.user_message_with(&reason, &[], &[]) {
                    eprintln!("[meow-core] failed to journal the turn_stop message: {error}");
                } else if let Err(error) = log.flush() {
                    eprintln!("[meow-core] failed to flush the turn_stop message: {error}");
                }
                messages.push(json!({ "role": "user", "content": reason }));
                state.session_messages += 1;
                continue;
            }
            state.turn_stop_blocks = 0;
            // 收尾同步闸（`runtime.ts:5425-5442`）：清单还有未完成步骤、本回合改过
            // 文件 → 落盘一条续跑指令再跑一轮；每回合最多拦一次。
            if plan_hints && !state.plan_gate_blocked && !host.aborted() {
                let steps = {
                    let entries = log.store().entries();
                    crate::plan_freshness::latest_plan_steps(entries)
                };
                let has_open = steps
                    .as_deref()
                    .is_some_and(crate::plan_freshness::has_open_steps);
                if state.plan.block_turn_end(has_open) {
                    let mut reason = crate::plan_freshness::FINISH_GATE.to_owned();
                    if let Some(steps) = steps.as_deref().filter(|steps| !steps.is_empty()) {
                        reason.push_str("\n\nCurrent checklist (latest snapshot):\n");
                        reason.push_str(&crate::plan_freshness::render_steps(steps));
                    }
                    // 落盘失败只告警：不能因为一条提醒写不进去就杀掉回合（Node 同）。
                    if let Err(error) = log.user_message_with(&reason, &[], &[]) {
                        eprintln!("[meow-core] failed to journal the plan gate message: {error}");
                    } else if let Err(error) = log.flush() {
                        eprintln!("[meow-core] failed to flush the plan gate message: {error}");
                    }
                    messages.push(json!({ "role": "user", "content": reason }));
                    state.session_messages += 1;
                    state.plan_gate_blocked = true;
                    continue;
                }
            }
            let reasoning = {
                let mut combined = carried_reasoning.clone();
                combined.push_str(outcome.message.reasoning.as_deref().unwrap_or(""));
                (!combined.is_empty()).then_some(combined)
            };
            let mut text = carried_content.clone();
            text.push_str(outcome.message.content.as_deref().unwrap_or(""));
            host.emit(meow_events::MeowEvent::new(
                meow_events::EventPayload::MessageComplete(meow_events::MessageComplete {
                    session_id: plan.session_id.clone(),
                    text,
                    reasoning: reasoning.clone(),
                    thinking_ms: state
                        .thinking_ms
                        .map(meow_events::JsNumber::from)
                        .filter(|_| reasoning.is_some()),
                }),
            ));
            return complete(host, log, plan, &mut state, &checkpoint.id);
        }

        if truncated {
            // 工具参数可能只写了一半：不执行，补上配对的 tool 结果避免历史非法。
            for call in &calls {
                if let Err(error) = log.tool_message(TRUNCATED_TOOL_OUTPUT, &call.id, &call.name) {
                    return fail(host, log, plan, &mut state, error.to_string());
                }
                messages.push(json!({
                    "role": "tool",
                    "content": TRUNCATED_TOOL_OUTPUT,
                    "tool_call_id": call.id,
                    "name": call.name,
                }));
                state.session_messages += 1;
            }
            carried_content.push_str(outcome.message.content.as_deref().unwrap_or(""));
            carried_reasoning.push_str(outcome.message.reasoning.as_deref().unwrap_or(""));
            match recover_output_limit(
                log,
                &mut messages,
                &mut output_limit_escalated,
                &mut output_limit_recoveries,
            ) {
                Ok(true) => continue,
                Ok(false) => {
                    return fail(host, log, plan, &mut state, TRUNCATED_TOOL_NOTE.to_owned());
                }
                Err(message) => return fail(host, log, plan, &mut state, message),
            }
        }

        state.tool_calls += calls.len();
        // 流中没提前启动的（写类、参数没闭合的）在这里串行跑
        let early_ids: Vec<&str> = early.iter().map(|call| call.id.as_str()).collect();
        let remaining: Vec<ToolCallInput> = calls
            .iter()
            .filter(|call| !early_ids.contains(&call.id.as_str()))
            .cloned()
            .collect();
        // 同一批里有多条前台 `task`：并发启动（Node 的 taskCalls 分支），结果最后回填。
        let mut parallel_task_ids = std::collections::HashSet::new();
        let mut parallel_tasks: Vec<StartedTask> = Vec::new();
        {
            let mut eligible = Vec::new();
            for call in &remaining {
                if call.name != "task" {
                    continue;
                }
                if let Ok(args) = task::validate_task_input(&call.arguments) {
                    if matches!(args.mode, TaskMode::Spawn | TaskMode::Fork) && !args.background {
                        eligible.push(call.id.clone());
                    }
                }
            }
            if eligible.len() > 1 {
                parallel_task_ids.extend(eligible);
            }
        }
        // 本批 afterToolCall 产生的门禁落账：工具消息先落盘，门禁报告排在它后面
        let mut batch_gate_reports: Vec<GovernanceGateReport> = Vec::new();
        for mut call in remaining {
            // 用户已停止：剩余工具不再执行，但补配对结果保证历史合法
            // （`agent-loop.ts` 的 abortedMessage）。
            if host.aborted() {
                const ABORTED_TOOL_OUTPUT: &str = "Tool call not executed: the turn was aborted.";
                let _ = log.tool_message(ABORTED_TOOL_OUTPUT, &call.id, &call.name);
                messages.push(json!({
                    "role": "tool",
                    "content": ABORTED_TOOL_OUTPUT,
                    "tool_call_id": call.id,
                    "name": call.name,
                }));
                state.session_messages += 1;
                tool_results.push((
                    call.clone(),
                    crate::tools::ToolOutcome::text(ABORTED_TOOL_OUTPUT, false),
                ));
                continue;
            }
            let mut input = parse_arguments(&call.arguments);
            // beforeToolCall（`runtime.ts:5652-5664`）：admit 之前拦下变更类工具。
            // 拦下的调用**不写** tool_call_started 日志（Node 也没走 executeToolCall），
            // 但 UI 事件与普通工具同形：tool_started → tool_output → tool_finished(false)。
            if let Some(reason) = host
                .governance()
                .and_then(|governance| governance.gate_reason(&call.name))
            {
                let output = governance::blocked_tool_output(reason);
                // `agent-loop.ts:616-623`（runTool）在拦截时补一条 UI 事件；
                // `runTask` / `runReadOnly` 的拦截分支**不发**事件（Node 现状）。
                // 治理门禁只会命中变更类工具与 task：task 走 runTask，其余走 runTool。
                if call.name != "task" {
                    host.emit(events::tool_started(
                        &plan.session_id,
                        &call.id,
                        &call.name,
                        input.clone(),
                    ));
                    host.emit(events::tool_output(
                        &plan.session_id,
                        &call.id,
                        &output,
                        false,
                    ));
                    host.emit(events::tool_finished(&plan.session_id, &call.id, false));
                }
                tool_results.push((call.clone(), crate::tools::ToolOutcome::text(output, false)));
                continue;
            }
            if let Err(error) = log.tool_call_started(
                &plan.turn_id,
                &call.id,
                &call.name,
                &meow_session::json::JsValue::parse(&call.arguments)
                    .unwrap_or_else(|_| meow_session::json::JsValue::Object(Default::default())),
            ) {
                return fail(host, log, plan, &mut state, error.to_string());
            }
            host.emit(events::tool_started(
                &plan.session_id,
                &call.id,
                &call.name,
                input.clone(),
            ));
            // 循环硬阻断（`runtime.ts:5851`）：强提醒压不住的同参死循环不再执行。
            if let Some(notice) = loop_guard.block_notice(&plan.session_id, &call.name, &input) {
                host.emit(events::tool_output(
                    &plan.session_id,
                    &call.id,
                    &notice,
                    false,
                ));
                host.emit(events::tool_finished(&plan.session_id, &call.id, false));
                tool_results.push((call.clone(), crate::tools::ToolOutcome::text(notice, false)));
                continue;
            }

            // 插件 hook：tool_call（block / ask / 改写执行参数）。Node 在审批门禁之前执行，
            // 改写后的参数才是后续审批与执行的真正入参；blocked / 非法改写直接回工具结果。
            let hook_ask = match run_tool_call_hook(host, &plan.session_id, &mut call, &mut input) {
                Ok(ask_reason) => ask_reason,
                Err(outcome) => {
                    host.emit(events::tool_output(
                        &plan.session_id,
                        &call.id,
                        &outcome.output,
                        false,
                    ));
                    host.emit(events::tool_finished(&plan.session_id, &call.id, false));
                    tool_results.push((call, *outcome));
                    continue;
                }
            };

            // admit 是治理控制面虚拟工具：不走审批，直接驱动 WorkflowRuntime
            // （`runtime.ts:9057-9105`）。
            if call.name == "admit" {
                let mut admitted = None;
                let mut run = None;
                let mut snapshot = None;
                if let Some(governance) = host.governance() {
                    let outcome = governance.admit(&input);
                    if outcome.is_ok() {
                        run = governance.state().cloned();
                        snapshot = governance.snapshot();
                    }
                    admitted = Some(outcome);
                }
                if let Some(outcome) = admitted {
                    if let Some(run) = run.as_ref() {
                        if let Err(error) = log
                            .store_mut()
                            .append_admission(&governance::admission_entry(run))
                            .and_then(|_| log.flush())
                        {
                            return fail(host, log, plan, &mut state, error.to_string());
                        }
                        host.emit(governance::admitted_event(&plan.session_id, run));
                    }
                    if let Some(snapshot) = snapshot.as_ref() {
                        host.emit(governance::roadmap_event(&plan.session_id, snapshot));
                    }
                    let (output, ok) = match &outcome {
                        meow_workflow::AdmitOutcome::Admitted { report } => (report.clone(), true),
                        meow_workflow::AdmitOutcome::Rejected { error } => {
                            (format!("Admission rejected: {error}"), false)
                        }
                    };
                    host.emit(events::tool_output(
                        &plan.session_id,
                        &call.id,
                        &output,
                        false,
                    ));
                    host.emit(events::tool_finished(&plan.session_id, &call.id, ok));
                    tool_results.push((call.clone(), crate::tools::ToolOutcome::text(output, ok)));
                    continue;
                }
            }

            // `ask_user` 虚拟工具（`runtime.ts:8878`）：emit 问题卡片 → 挂起 → 回答作为工具结果。
            // 纯交互、零副作用，所以不受审批模式影响（plan / 只读模式同样可用）。
            if call.name == "ask_user" {
                let questions = ask_questions(&input);
                host.emit(events::ask_user(
                    &plan.session_id,
                    &call.id,
                    questions.clone(),
                ));
                let raw = host.ask(&plan.session_id, &call.id, &questions);
                let output = ask_output(&questions, &raw);
                host.emit(events::tool_output(
                    &plan.session_id,
                    &call.id,
                    &output,
                    false,
                ));
                host.emit(events::tool_finished(&plan.session_id, &call.id, true));
                tool_results.push((call.clone(), crate::tools::ToolOutcome::text(output, true)));
                continue;
            }

            // `update_plan`：虚拟工具——校验 → `appendPlan` → 广播 `plan_updated` →
            // 结果写进工具消息（`runtime.ts:9019`）。计划随历史落盘，下一轮前缀可原样复用。
            if call.name == "update_plan" {
                if let Some(hook_reason) = hook_ask.as_deref() {
                    match approve_hook_ask(host, log, plan, &call, &input, hook_reason) {
                        Ok(None) => {}
                        Ok(Some(denied)) => {
                            host.emit(events::tool_output(
                                &plan.session_id,
                                &call.id,
                                &denied.output,
                                false,
                            ));
                            host.emit(events::tool_finished(&plan.session_id, &call.id, false));
                            tool_results.push((call.clone(), denied));
                            continue;
                        }
                        Err(message) => return fail(host, log, plan, &mut state, message),
                    }
                }
                let (output, ok) = match validate_plan_input(&input) {
                    Ok((steps, explanation)) => {
                        let steps_value = plan_steps_value(&steps);
                        if let Err(error) = log
                            .store_mut()
                            .append_plan(&steps_value, explanation.clone().map(Into::into))
                        {
                            return fail(host, log, plan, &mut state, error.to_string());
                        }
                        let _ = log.store_mut().flush();
                        host.emit(events::plan_updated(
                            &plan.session_id,
                            steps.clone(),
                            explanation.clone(),
                        ));
                        // 只有成功的 update_plan 才清零计数（Node 失败也清，会吞掉
                        // 下一次合理提醒）
                        state.plan.record_plan_update();
                        (
                            format!(
                                "Updated plan:
{}",
                                render_plan(&steps)
                            ),
                            true,
                        )
                    }
                    Err(error) => (error, false),
                };
                let mut outcome = crate::tools::ToolOutcome::text(output, ok);
                apply_tool_result_hook(host, &plan.session_id, &call, &input, &mut outcome);
                host.emit(events::tool_output(
                    &plan.session_id,
                    &call.id,
                    &outcome.output,
                    false,
                ));
                host.emit(events::tool_finished(
                    &plan.session_id,
                    &call.id,
                    outcome.ok,
                ));
                tool_results.push((call.clone(), outcome));
                continue;
            }

            // 审批：与 Node `executeToolCall` 一致的门禁顺序（full / auto / 规则 / 询问）。
            let mut decision = crate::approval::ApprovalDecision::Approved;
            let mut early_outcome: Option<crate::tools::ToolOutcome> = None;
            let tool_name = call.name.as_str();
            let git_mutating =
                tool_name == "git" && meow_tool_misc::git::is_mutating_git_action(&input);
            let builtin_approval_tool =
                crate::approval::requires_approval_in_turn(tool_name) || git_mutating;
            let host_approval_tool = host.tool_requires_approval(tool_name);
            let approval_tool = builtin_approval_tool || host_approval_tool;
            // tool_call hook 的 `permission:"ask"`：除虚拟工具（task / update_plan 在各自分支处理，
            // ask_user / context_status / admit 忽略）外，任何工具都必须走审批（含 auto / full）。
            let hook_ask_active = hook_ask.is_some()
                && !matches!(
                    tool_name,
                    "task" | "update_plan" | "ask_user" | "context_status" | "admit"
                )
                && !((chat_mode == "plan" || plan.approval_mode == "read-only")
                    && (approval_tool || tool_name.starts_with("mcp__")));
            let gate_active = if chat_mode == "plan" || plan.approval_mode == "read-only" {
                hook_ask_active
            } else {
                approval_tool || hook_ask_active
            };
            let mut hook_denied_output: Option<String> = None;
            let mut decided_by_hook = false;
            if gate_active && decision.is_approved() {
                let workspace_path = plan.workspace.as_deref().map(std::path::Path::new);
                let writable_tool = crate::approval::is_writable_root_tool(tool_name);
                let allow_outside = plan.approval_mode == "full";
                let violation = if writable_tool {
                    workspace_path.and_then(|workspace| {
                        crate::approval::writable_root_violation(workspace, tool_name, &input)
                    })
                } else {
                    None
                };
                let writable_target = writable_tool && violation.is_none();
                let command = if tool_name == "run_command" {
                    match input.get("command") {
                        Some(Value::String(text)) => text.clone(),
                        _ => String::new(),
                    }
                } else {
                    String::new()
                };
                let command_risk = if tool_name == "run_command" {
                    meow_approval::assess_command_risk(&command)
                } else {
                    None
                };
                let policy_decision = if tool_name == "run_command" {
                    workspace_path.and_then(|workspace| {
                        crate::approval::load_command_policy(workspace).and_then(|policy| {
                            meow_approval::match_command_policy(&policy, &command)
                        })
                    })
                } else {
                    None
                };
                if plan.approval_mode != "full" && writable_tool && !writable_target {
                    // 非 full 模式下工作区外的写/改注定被路径守卫拒绝：直接报错，不弹无效审批。
                    let target = violation
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| "the target path".to_owned());
                    early_outcome = Some(crate::tools::ToolOutcome::text(
                        format!(
                            "Tool {tool_name} rejected: {target} is outside the workspace. Switch to full-access mode to write outside it."
                        ),
                        false,
                    ));
                } else if let Some(denied) = policy_decision
                    .as_ref()
                    .filter(|decision| decision.action == meow_approval::CommandPolicyAction::Deny)
                {
                    // 项目命令 policy：deny 直接拒绝（与 run_code 桥接同一条文案）。
                    let reason = match denied.rule.reason.as_deref() {
                        Some(reason) => format!(": {reason}"),
                        None => ".".to_owned(),
                    };
                    early_outcome = Some(crate::tools::ToolOutcome::text(
                        format!(
                            "Tool {tool_name} rejected by project policy \"{}\"{reason}",
                            denied.rule.id
                        ),
                        false,
                    ));
                } else {
                    let policy_asks = policy_decision.as_ref().is_some_and(|decision| {
                        decision.action == meow_approval::CommandPolicyAction::Ask
                    });
                    let policy_allows = policy_decision.as_ref().is_some_and(|decision| {
                        decision.action == meow_approval::CommandPolicyAction::Allow
                    }) && command_risk
                        .as_ref()
                        .is_none_or(|risk| risk.level != meow_approval::CommandRiskLevel::High);
                    let force_delete_confirm = (tool_name == "delete_file"
                        && plan.approval_mode != "full")
                        || (tool_name == "run_command"
                            && {
                                let settings = meow_sandbox::get_sandbox_settings();
                                settings.enabled && settings.confirm_delete
                            }
                            && meow_approval::is_file_deletion_command(&command));
                    let force_background_confirm = tool_name == "run_command"
                        && input.get("background").and_then(Value::as_bool) == Some(true)
                        && plan.approval_mode != "full";
                    let force_git_confirm = tool_name == "git"
                        && meow_tool_misc::git::is_force_approval_git_action(&input);
                    let force_confirm =
                        force_delete_confirm || force_background_confirm || force_git_confirm;
                    let remembered_rule = if !force_confirm
                        && !hook_ask_active
                        && plan.approval_mode != "read-only"
                    {
                        workspace_path.and_then(|workspace| {
                            crate::approval::try_remembered_rule(
                                workspace,
                                tool_name,
                                &input,
                                command_risk.as_ref(),
                                allow_outside,
                            )
                        })
                    } else {
                        None
                    };
                    let auto_reason = crate::approval::auto_approval_reason(
                        tool_name,
                        writable_target,
                        command_risk.as_ref(),
                    );
                    let mut ask_reason: Option<&str> = None;
                    if force_confirm || policy_asks || hook_ask_active {
                        ask_reason = (!force_confirm && policy_asks).then_some("policy");
                    }
                    let auto_approved_reason: Option<Option<&str>> =
                        if force_confirm || policy_asks || hook_ask_active {
                            None
                        } else if policy_allows {
                            Some(Some("policy"))
                        } else if plan.approval_mode == "full" {
                            Some(None)
                        } else if plan.approval_mode == "auto" && auto_reason.is_some() {
                            Some(auto_reason)
                        } else if remembered_rule.is_some() {
                            Some(Some("rule"))
                        } else {
                            None
                        };
                    if let Some(reason) = auto_approved_reason {
                        decision = crate::approval::ApprovalDecision::Approved;
                        if let Err(error) = log.approval(
                            &call.id,
                            &call.name,
                            &to_js(&input),
                            true,
                            &plan.turn_id,
                            reason,
                        ) {
                            return fail(host, log, plan, &mut state, error.to_string());
                        }
                    } else {
                        // 询问分支（ask / auto 下越界写与高危命令 / force 确认 / hookAsk）
                        let targets = if writable_tool {
                            workspace_path
                                .map(|workspace| {
                                    crate::approval::approval_target_files(
                                        workspace,
                                        tool_name,
                                        &input,
                                        allow_outside,
                                    )
                                })
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let versions = crate::approval::capture_versions(&targets);
                        let mut preview = workspace_path.and_then(|workspace| {
                            crate::approval::preview_diff(tool_name, &input, workspace)
                        });
                        let mut request = crate::approval::ApprovalRequest {
                            call_id: call.id.clone(),
                            session_id: plan.session_id.clone(),
                            workspace: plan.workspace.clone(),
                            tool: call.name.clone(),
                            input: input.clone(),
                            diff: preview.clone(),
                            risk: command_risk.as_ref().map(crate::approval::event_risk),
                            stale: false,
                            hook_reason: hook_ask.clone(),
                            sandbox_escape: None,
                            parent_session_id: None,
                            agent_id: None,
                            agent_description: None,
                        };
                        if let Err(error) = log.approval_requested(
                            &plan.turn_id,
                            &call.id,
                            &call.name,
                            &to_js(&input),
                            preview.as_deref(),
                            command_risk.as_ref(),
                        ) {
                            return fail(host, log, plan, &mut state, error.to_string());
                        }
                        // Node `awaitApproval`：发事件前先 flush，UI/重启恢复才能看到这条申请。
                        if let Err(error) = log.flush() {
                            return fail(host, log, plan, &mut state, error.to_string());
                        }
                        host.emit(approval_required_with_hook_reason(
                            &request,
                            preview.as_deref(),
                            command_risk.as_ref(),
                            hook_ask.as_deref(),
                        ));
                        // PermissionRequest hook 与人工审批并行（Node 先注册弹窗再跑 hook）：
                        // hook 明确 allow/deny 时立即结算并记 `permission_request_hook`；
                        // force 确认（删除 / 后台 / 高危 git）不走 hook。`ask` 等于没决定。
                        let mut rechecked = false;
                        let mut stale_aborted = false;
                        if !force_confirm
                            && let Some(hook) =
                                run_permission_request_hook(host, &plan.session_id, &call, &input)
                        {
                            match hook.get("permission").and_then(Value::as_str) {
                                Some("allow") => {
                                    decision = crate::approval::ApprovalDecision::Approved;
                                    decided_by_hook = true;
                                }
                                Some("deny") => {
                                    let reason = hook
                                        .get("reason")
                                        .and_then(Value::as_str)
                                        .filter(|reason| !reason.is_empty());
                                    let label =
                                        reason.unwrap_or("denied by PermissionRequest hook");
                                    hook_denied_output = Some(format!(
                                        "Permission denied by hook: {label}.{}",
                                        crate::approval::DENIAL_GUIDANCE
                                    ));
                                    decision = crate::approval::ApprovalDecision::Denied {
                                        feedback: None,
                                    };
                                    decided_by_hook = true;
                                }
                                _ => {}
                            }
                        }
                        if !decided_by_hook {
                            decision = host.approve(&request);
                        }
                        if decision.is_approved() && !targets.is_empty() {
                            let current = crate::approval::capture_versions(&targets);
                            if current != versions {
                                // 文件在审批期间被外部改动：重算预览并只重问一次。
                                rechecked = true;
                                preview = workspace_path.and_then(|workspace| {
                                    crate::approval::preview_diff(tool_name, &input, workspace)
                                });
                                request.diff = preview.clone();
                                request.stale = true;
                                if let Err(error) = log.approval_requested(
                                    &plan.turn_id,
                                    &call.id,
                                    &call.name,
                                    &to_js(&input),
                                    preview.as_deref(),
                                    command_risk.as_ref(),
                                ) {
                                    return fail(host, log, plan, &mut state, error.to_string());
                                }
                                if let Err(error) = log.flush() {
                                    return fail(host, log, plan, &mut state, error.to_string());
                                }
                                host.emit(approval_required_with_hook_reason(
                                    &request,
                                    preview.as_deref(),
                                    command_risk.as_ref(),
                                    hook_ask.as_deref(),
                                ));
                                // stale 二次确认不走 PermissionRequest hook（Node `awaitApproval`）。
                                decision = host.approve(&request);
                                decided_by_hook = false;
                                if decision.is_approved() {
                                    let settled = crate::approval::capture_versions(&targets);
                                    if settled != current {
                                        // 还在变：放弃执行，避免「批的是 A、写的是 B」。
                                        if let Err(error) = log.approval(
                                            &call.id,
                                            &call.name,
                                            &to_js(&input),
                                            false,
                                            &plan.turn_id,
                                            Some("stale"),
                                        ) {
                                            return fail(
                                                host,
                                                log,
                                                plan,
                                                &mut state,
                                                error.to_string(),
                                            );
                                        }
                                        host.emit(crate::approval::approval_resolved_event(
                                            &plan.session_id,
                                            &call.id,
                                            &crate::approval::ApprovalDecision::Denied {
                                                feedback: None,
                                            },
                                        ));
                                        early_outcome = Some(crate::tools::ToolOutcome::text(
                                            "The target file kept changing while the approval was open, so nothing was written. Re-read the file and retry.",
                                            false,
                                        ));
                                        stale_aborted = true;
                                    }
                                }
                            }
                        }
                        if !stale_aborted {
                            let aborted_wait =
                                !decision.is_approved() && !decided_by_hook && host.aborted();
                            if decision.is_approved()
                                && !rechecked
                                && !force_confirm
                                && !decided_by_hook
                                && let (Some(scope), Some(workspace)) =
                                    (decision.remember_scope(), workspace_path)
                            {
                                // 规则写入失败不打断回合（Node `.catch(() => undefined)`）。
                                let _ = crate::approval::remember_approval(
                                    workspace, tool_name, &input, scope, &targets, &versions,
                                );
                            }
                            if let Err(error) = log.approval(
                                &call.id,
                                &call.name,
                                &to_js(&input),
                                decision.is_approved(),
                                &plan.turn_id,
                                if rechecked {
                                    Some("stale_rechecked")
                                } else if decided_by_hook {
                                    Some("permission_request_hook")
                                } else if aborted_wait {
                                    Some("aborted")
                                } else {
                                    ask_reason
                                },
                            ) {
                                return fail(host, log, plan, &mut state, error.to_string());
                            }
                            let by = if decided_by_hook && !rechecked {
                                meow_events::ApprovalBy::Hook
                            } else if aborted_wait {
                                meow_events::ApprovalBy::Abort
                            } else {
                                meow_events::ApprovalBy::User
                            };
                            host.emit(crate::approval::approval_resolved_event_by(
                                &plan.session_id,
                                &call.id,
                                &decision,
                                by,
                            ));
                        }
                    }
                }
            }

            let executed = early_outcome.is_none() && decision.is_approved();
            if executed && gate_active && host_approval_tool && !builtin_approval_tool {
                // 动态工具的审批已由统一门禁处理；host runner 不再重复询问。
                runner.mark_approved(&call.id);
            }
            // 计划文档写入是自动批准的：补一条审批记录留痕（Node `runtime.ts:9081`）。
            if executed
                && chat_mode == "plan"
                && crate::approval::is_writable_root_tool(tool_name)
                && host.within_plans_dir(tool_name, &input)
                && let Err(error) = log.approval(
                    &call.id,
                    &call.name,
                    &to_js(&input),
                    true,
                    &plan.turn_id,
                    Some("plan_mode"),
                )
            {
                return fail(host, log, plan, &mut state, error.to_string());
            }
            // 审阅记录：执行写/改前捕获 before 内容（Node `captureBeforeAll`）。
            let review_captures = if executed && crate::approval::is_writable_root_tool(tool_name) {
                plan.workspace
                    .as_deref()
                    .map(|workspace| {
                        capture_review_targets(
                            std::path::Path::new(workspace),
                            tool_name,
                            &input,
                            plan.approval_mode == "full",
                        )
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut outcome = if let Some(outcome) = early_outcome {
                outcome
            } else {
                match &decision {
                    crate::approval::ApprovalDecision::Approved
                    | crate::approval::ApprovalDecision::ApprovedWithRemember { .. }
                        if call.name == "task" =>
                    {
                        match (task_config.as_ref(), task_state.as_mut()) {
                            (Some(config), Some(task_state)) => {
                                // 计划模式禁止子 Agent：Node 在 approveHookAsk 之前就拒绝，
                                // 这里让 run_task_call_inner 统一回 planModeRejection。
                                if let Some(hook_reason) = hook_ask.as_deref()
                                    && host.chat_mode() != "plan"
                                {
                                    match approve_hook_ask(
                                        host,
                                        log,
                                        plan,
                                        &call,
                                        &input,
                                        hook_reason,
                                    ) {
                                        Ok(None) => {}
                                        Ok(Some(denied)) => {
                                            host.emit(events::tool_output(
                                                &plan.session_id,
                                                &call.id,
                                                &denied.output,
                                                false,
                                            ));
                                            host.emit(events::tool_finished(
                                                &plan.session_id,
                                                &call.id,
                                                false,
                                            ));
                                            tool_results.push((call.clone(), denied));
                                            continue;
                                        }
                                        Err(message) => {
                                            return fail(host, log, plan, &mut state, message);
                                        }
                                    }
                                }
                                let parallel = parallel_task_ids.contains(&call.id);
                                match run_task_call(
                                    host, log, runner, plan, config, task_state, &call, parallel,
                                )
                                .await
                                {
                                    Ok(TaskCallOutcome::Done(outcome)) => outcome,
                                    Ok(TaskCallOutcome::Started(started)) => {
                                        parallel_tasks.push(started);
                                        continue;
                                    }
                                    Err(message) => {
                                        return fail(host, log, plan, &mut state, message);
                                    }
                                }
                            }
                            _ => crate::tools::execute_catching_panic(runner, &call),
                        }
                    }
                    crate::approval::ApprovalDecision::Approved
                    | crate::approval::ApprovalDecision::ApprovedWithRemember { .. } => {
                        // `runToolWithSandboxEscape`：首跑恒 `enforce`，被写沙箱拦下且不是
                        // `unknown_denied` 时问一次审批，批准后 `bypass` 重跑一次。
                        let context = crate::sandbox_escape::EscapeContext {
                            session_id: &plan.session_id,
                            workspace: plan.workspace.as_deref(),
                            turn_id: Some(plan.turn_id.as_str()),
                            call_id: &call.id,
                            tool: &call.name,
                            input: &input,
                        };
                        let hooked_started =
                            emit_tool_execution_start(host, &plan.session_id, &call, &input, false);
                        match crate::sandbox_escape::run_with_escape(
                            host,
                            log,
                            &context,
                            |bypass| {
                                crate::tools::execute_sandbox_override_catching_panic(
                                    runner, &call, bypass,
                                )
                            },
                        ) {
                            Ok(outcome) => {
                                emit_tool_execution_end(
                                    host,
                                    &plan.session_id,
                                    &call.id,
                                    &call.name,
                                    hooked_started.as_ref(),
                                    &outcome.output,
                                    outcome.ok,
                                );
                                outcome
                            }
                            Err(error) => {
                                let message = error.to_string();
                                emit_tool_execution_end(
                                    host,
                                    &plan.session_id,
                                    &call.id,
                                    &call.name,
                                    hooked_started.as_ref(),
                                    &message,
                                    false,
                                );
                                return fail(host, log, plan, &mut state, message);
                            }
                        }
                    }
                    crate::approval::ApprovalDecision::Denied { .. } => {
                        crate::tools::ToolOutcome::text(
                            hook_denied_output
                                .clone()
                                .unwrap_or_else(|| crate::approval::denial_output(&decision)),
                            false,
                        )
                    }
                }
            };
            if executed {
                // 插件 hook：tool_result（可改写 output/ok）。Node 在 tool_execution_end
                // 之后、tool_output 事件之前执行。
                apply_tool_result_hook(host, &plan.session_id, &call, &input, &mut outcome);
            }

            // 计划新鲜度：真正执行的写类调用计入改动量。审批被拒不计数（文件没变，
            // Node 会计；这里取更合理的口径），失败但执行过的仍计数（与 Node 一致）。
            if executed {
                state.plan.record_tool(&call.name, Some(&input));
            }

            // 桥接审批回写：`run_code` 子调用的审批发生在 runner 内部（`runtime.ts:8556/
            // 8563` 的 `awaitApproval` + `appendApproval`），宿主拿不到 SessionStore，
            // 所以等调用返回后在这里收割并按 Node 的键序落盘。
            for record in runner.take_approval_records() {
                let written = match record {
                    crate::tools::ApprovalLogRecord::Requested {
                        call_id,
                        tool,
                        input,
                        diff,
                        risk,
                    } => log.approval_requested(
                        &plan.turn_id,
                        &call_id,
                        &tool,
                        &to_js(&input),
                        diff.as_deref(),
                        risk.as_ref(),
                    ),
                    crate::tools::ApprovalLogRecord::Resolved {
                        call_id,
                        tool,
                        input,
                        approved,
                        reason,
                    } => log.approval(
                        &call_id,
                        &tool,
                        &to_js(&input),
                        approved,
                        &plan.turn_id,
                        reason.as_deref(),
                    ),
                };
                if let Err(error) = written {
                    return fail(host, log, plan, &mut state, error.to_string());
                }
            }

            // 写类工具：落 file_change 条目并发 file_changed（仅成功且确有变化；多文件工具逐目标）。
            if executed && outcome.ok {
                let operation_name = file_change_operation_name(&call.name);
                let operation = file_change_operation(&call.name);
                for capture in &review_captures {
                    let after = if call.name == "write_file" {
                        Some(
                            input
                                .get("content")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        )
                    } else {
                        std::fs::read_to_string(&capture.file).ok()
                    };
                    let diff = match after {
                        Some(after) => meow_edit::render_diff(
                            &capture.target,
                            capture.before.as_deref().unwrap_or(""),
                            &after,
                        ),
                        None => capture
                            .before
                            .as_deref()
                            .and_then(|before| meow_edit::render_diff(&capture.target, before, "")),
                    };
                    let Some(diff) = diff else {
                        continue;
                    };
                    let stats = meow_edit::count_diff_stats(&diff);
                    match state.files.iter_mut().find(|file| file.0 == capture.target) {
                        Some(existing) => {
                            existing.1 += stats.added as u64;
                            existing.2 += stats.removed as u64;
                        }
                        None => state.files.push((
                            capture.target.clone(),
                            stats.added as u64,
                            stats.removed as u64,
                        )),
                    }
                    if let Err(error) = log.file_change(&capture.target, operation_name, &diff) {
                        return fail(host, log, plan, &mut state, error.to_string());
                    }
                    host.emit(meow_events::MeowEvent::new(
                        meow_events::EventPayload::FileChanged(meow_events::FileChanged {
                            session_id: plan.session_id.clone(),
                            call_id: Some(call.id.clone()),
                            path: capture.target.clone(),
                            operation,
                            added: Some(meow_events::JsNumber::from(stats.added as f64)),
                            removed: Some(meow_events::JsNumber::from(stats.removed as f64)),
                        }),
                    ));
                }
            }

            note_compaction_reads(host, plan, &call, &input, &outcome);
            emit_tool_output(host, &plan.session_id, &call.id, &outcome);
            host.emit(events::tool_finished(
                &plan.session_id,
                &call.id,
                outcome.ok,
            ));
            if let Some(report) = governance_after_tool(host, &call, &input) {
                batch_gate_reports.push(report);
            }
            tool_results.push((call.clone(), outcome));
        }

        // 并行前台子 Agent：等全部完成，按原调用顺序回填回执与结算条目。
        for started in parallel_tasks {
            let completion = wait_parallel_task(host, &started);
            if let Some(completion) = completion.as_ref() {
                if let Err(error) = log
                    .store_mut()
                    .append_subagent(&completion.entry)
                    .and_then(|_| log.flush())
                {
                    return fail(host, log, plan, &mut state, error.to_string());
                }
            }
            let mut result = match completion.as_ref().map(|completion| completion.status) {
                Some(SubagentStatus::Completed) => task::completed_receipt(
                    completion
                        .as_ref()
                        .map(|completion| completion.report.as_str())
                        .unwrap_or_default(),
                    &started.agent_id,
                ),
                Some(SubagentStatus::Aborted) | None => task::aborted_receipt(),
                Some(_) => task::failed_run_receipt(
                    completion
                        .as_ref()
                        .and_then(|completion| completion.error.as_deref()),
                    completion
                        .as_ref()
                        .map(|completion| completion.report.as_str())
                        .unwrap_or_default(),
                ),
            };
            if let Some(usage) = completion
                .as_ref()
                .and_then(|completion| completion.usage.clone())
            {
                result = result.with_usage(usage);
            }
            let Some(task_state) = task_state.as_mut() else {
                return fail(
                    host,
                    log,
                    plan,
                    &mut state,
                    "task state is unavailable".to_owned(),
                );
            };
            task_state.live_foreground = task_state.live_foreground.saturating_sub(1);
            let result = task::finish_receipt(result, task_state);
            let mut outcome = crate::tools::ToolOutcome::text(result.output.clone(), result.ok);
            let hook_input_value = parse_arguments(&started.call.arguments);
            if let Some(started_at) = started.hook_started_at {
                let input = hook_input(&hook_input_value);
                emit_tool_execution_end(
                    host,
                    &plan.session_id,
                    &started.call.id,
                    &started.call.name,
                    Some(&(started_at, input)),
                    &outcome.output,
                    outcome.ok,
                );
            }
            apply_tool_result_hook(
                host,
                &plan.session_id,
                &started.call,
                &hook_input_value,
                &mut outcome,
            );
            emit_tool_output(host, &plan.session_id, &started.call.id, &outcome);
            host.emit(events::tool_finished(
                &plan.session_id,
                &started.call.id,
                outcome.ok,
            ));
            tool_results.push((started.call.clone(), outcome));
        }

        // 交替循环检测（`agent-loop.ts:591-596`）：任何可能有副作用的调用（写类 / 命令 /
        // 子 Agent）都会清空窗口，只有「纯只读原地打转」才计数 —— A/B 来回横跳只提醒。
        let mut budget_notes: HashMap<String, String> = HashMap::new();
        for call in &calls {
            let mutating = call.name == "task" || !runner.is_parallel_safe(&call.name);
            if let Some(reminder) = budget.observe_call(
                &crate::guards::call_signature(&call.name, &call.arguments),
                mutating,
            ) {
                budget_notes.insert(call.id.clone(), reminder);
            }
        }

        // 结果按调用顺序回填（`Promise.all` 语义），工具消息统一在批后落盘。
        // 提醒只改工具消息内容（`withBudgetNote` / `noteLoopResult`），不改已发出的事件。
        for call in &calls {
            let Some(index) = tool_results.iter().position(|(item, _)| item.id == call.id) else {
                continue;
            };
            let mut content = tool_results[index].1.output.clone();
            if let Some(note) = budget_notes.remove(&call.id) {
                content = format!(
                    "{content}

{note}"
                );
            }
            let reminder = loop_guard.note_result(
                &plan.session_id,
                &call.name,
                &parse_arguments(&call.arguments),
                &content,
            );
            if !reminder.is_empty() {
                content = format!(
                    "{content}

{reminder}"
                );
            }
            tool_results[index].1.output = content.clone();
            let images = tool_results[index].1.images.clone();
            let documents = tool_results[index].1.documents.clone();
            let videos = tool_results[index].1.videos.clone();
            if let Err(error) =
                log.tool_message_with(&content, &call.id, &call.name, &images, &documents, &videos)
            {
                return fail(host, log, plan, &mut state, error.to_string());
            }
            let mut message = serde_json::Map::new();
            message.insert("role".to_owned(), Value::from("tool"));
            message.insert("content".to_owned(), Value::from(content));
            message.insert("tool_call_id".to_owned(), Value::from(call.id.clone()));
            message.insert("name".to_owned(), Value::from(call.name.clone()));
            if !images.is_empty() {
                message.insert("images".to_owned(), Value::Array(images));
            }
            if !documents.is_empty() {
                message.insert("documents".to_owned(), Value::Array(documents));
            }
            if !videos.is_empty() {
                message.insert("videos".to_owned(), Value::Array(videos));
            }
            messages.push(Value::Object(message));
            state.session_messages += 1;
        }

        // afterToolCall 的门禁落账（`noteRootMutation`）：条目排在工具消息之后、
        // 事件排在 tool_finished 之后，与 Node 的 afterToolCall 时机一致。
        for report in batch_gate_reports {
            if let Err(error) = log
                .store_mut()
                .append_gate_report(&governance::gate_report_entry(
                    &report.lane_id,
                    &report.gate,
                    meow_workflow::GateVerdict::Pass,
                    &report.agent_id,
                    &report.message,
                ))
                .and_then(|_| log.flush())
            {
                return fail(host, log, plan, &mut state, error.to_string());
            }
            host.emit(governance::gate_event(
                &plan.session_id,
                &report.lane_id,
                &report.gate,
                meow_workflow::GateVerdict::Pass,
                Some(&report.agent_id),
                &report.message,
            ));
            if let Some(governance) = host.governance() {
                if let Some(snapshot) = governance.snapshot() {
                    host.emit(governance::roadmap_event(&plan.session_id, &snapshot));
                }
            }
        }

        // `context_status action=compact`：在工具批次之后的安全点执行手动压缩。
        if host.take_manual_compaction() {
            match compaction_hook::perform(
                host,
                log,
                compaction_hook::CompactionRequest {
                    session_id: &plan.session_id,
                    turn_id: Some(&plan.turn_id),
                    provider: &turn_provider,
                    tools: &plan.tools,
                    system_messages: &system_messages,
                    messages: &messages,
                    reason: "manual",
                    allow_emergency: false,
                },
            )
            .await
            {
                Ok(rebuilt) => {
                    state.governance.clear_usage_anchor();
                    state.session_messages =
                        compaction_hook::effective_messages(log.store().entries()).len();
                    budget.rebase(meow_context::estimate_messages_tokens(&rebuilt) + tool_tokens);
                    messages = rebuilt;
                }
                Err(message) => {
                    // 工具已回「已安排」；压缩失败只记录，不拖垮回合。
                    eprintln!("[meow-core] manual compaction failed: {message}");
                }
            }
        }

        // 用户插话（`subagent_steer`）：每轮工具批次结束后注入子 Agent 上下文并落盘，
        // 从下一轮请求开始生效。根 Agent 没有插话通道，`take_steer_messages` 恒空。
        for steer in host.take_steer_messages() {
            if let Err(error) = log.user_message(&steer.text).and_then(|_| log.flush()) {
                return fail(host, log, plan, &mut state, error.to_string());
            }
            messages.push(json!({ "role": "user", "content": steer.text }));
            state.session_messages += 1;
            host.steer_delivered(&steer);
        }

        // prepareNextTurn：计划新鲜度提醒（`runtime.ts:5475-5506`）。
        // ephemeral，不落会话；plan 模式跳过「建清单」（只交付计划文档）。
        if plan_hints {
            let steps = {
                let entries = log.store().entries();
                crate::plan_freshness::latest_plan_steps(entries)
            };
            let has_plan = steps.as_ref().is_some_and(|steps| !steps.is_empty());
            let has_open = steps
                .as_deref()
                .is_some_and(crate::plan_freshness::has_open_steps);
            match state
                .plan
                .decide_nudge(has_plan, has_open, chat_mode != "plan")
            {
                Some(crate::plan_freshness::NudgeKind::Update) => {
                    let mut text = crate::plan_freshness::UPDATE_NUDGE.to_owned();
                    if let Some(steps) = steps.as_deref().filter(|steps| !steps.is_empty()) {
                        text.push_str("\n\nCurrent checklist (latest snapshot):\n");
                        text.push_str(&crate::plan_freshness::render_steps(steps));
                    }
                    messages.push(json!({ "role": "user", "content": text }));
                }
                Some(crate::plan_freshness::NudgeKind::Create) => {
                    messages.push(json!({
                        "role": "user",
                        "content": crate::plan_freshness::CREATE_NUDGE,
                    }));
                }
                None => {}
            }
        }

        // prepareNextTurn：run 活跃时给下一轮请求尾部注入 frontier 提醒
        // （`runtime.ts:5575-5578`）。ephemeral：只进本轮循环的消息列表，不落会话。
        if task_config.is_some() {
            let frontier = host.governance().and_then(|governance| {
                (governance.applies() && governance.active())
                    .then(|| governance.frontier())
                    .flatten()
            });
            if let Some(frontier) = frontier {
                messages.push(json!({
                    "role": "user",
                    "content": governance::frontier_message(&frontier),
                }));
            }
        }
    }
}

/// 一条 `afterToolCall` 产生的门禁落账（根侧实现证据）。
struct GovernanceGateReport {
    lane_id: String,
    gate: String,
    agent_id: String,
    message: String,
}

/// `afterToolCall` 的治理段：根 Agent 自己写文件即 T1 的 G4 证据（`noteRootMutation`）。
/// 只认 `write_file` / `edit_file` / `multi_edit` ——与 Node 的 `writablePaths` 调用点一致。
fn governance_after_tool(
    host: &mut dyn TurnHost,
    call: &ToolCallInput,
    input: &Value,
) -> Option<GovernanceGateReport> {
    if !matches!(
        call.name.as_str(),
        "write_file" | "edit_file" | "multi_edit"
    ) {
        return None;
    }
    let path = first_writable_path(&call.name, input)?;
    let governance = host.governance()?;
    let message = governance.note_root_mutation(&path)?;
    let lane_id = governance
        .state()
        .and_then(|run| run.lanes.first())
        .map(|lane| lane.id.clone())
        .unwrap_or_else(|| meow_workflow::MAIN_LANE_ID.to_owned());
    Some(GovernanceGateReport {
        lane_id,
        gate: "G4".to_owned(),
        agent_id: "root".to_owned(),
        message,
    })
}

/// `writablePaths(tool, input)[0]`：多文件工具取第一条路径。
fn first_writable_path(tool: &str, input: &Value) -> Option<String> {
    if tool == "multi_edit" {
        if let Some(path) = input
            .get("edits")
            .and_then(Value::as_array)
            .and_then(|edits| edits.first())
            .and_then(|edit| edit.get("path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            return Some(path.to_owned());
        }
    }
    input
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

/// 首个正文 / 思考增量到达：同时记回合级（firstTokenMs）与本轮级（速度分母）。
///
/// 时间由调用方传入：契约测试的时钟按 Node 的实际取时次数排队，这里不能多取一次。
fn mark_first_delta_at(state: &mut TurnState, now: f64) {
    if state.round_first_delta_at.is_none() {
        state.round_first_delta_at = Some(now);
    }
    if state.first_delta_at.is_none() {
        state.first_delta_at = Some(now);
    }
}

/// 回合进行中的记账（起点、累计用量、工具条数）。
struct TurnState {
    /// `runPrompt` 的起点（`turn_complete.durationMs` 的基准）
    started_at: f64,
    /// `runAgentLoop` 的起点（`metrics.responseMs` 的基准）
    loop_started_at: f64,
    totals: Totals,
    tool_calls: usize,
    /// 裁剪 / 前缀 / 缓存诊断的回合内状态（`runtime.ts` 的同名 runtime 字段）
    governance: TurnGovernance,
    /// 会话里已落盘的非 system 消息条数（用量锚点的 `messageCount`）
    session_messages: usize,
    /// 最近一轮的生成速度（`metrics.tokensPerSecond`）
    last_speed: Option<f64>,
    /// 首个正文 / 思考增量出现的时刻（`metrics.firstTokenMs` 的基准，跨轮只记第一次）
    first_delta_at: Option<f64>,
    /// 本轮首个增量出现的时刻（`tokensPerSecond` 的起点；每轮调用前清空）
    round_first_delta_at: Option<f64>,
    /// 回合级文件改动（`turn_complete.files`，同一文件多次编辑累加）
    files: Vec<(String, u64, u64)>,
    /// 本回合第几轮模型调用（partial 检查点的 `round` 字段）
    partial_round: u32,
    /// 当前轮次的半截回答（`partialDraft`）
    partial: Option<PartialDraft>,
    /// 本回合的 checkpoint id（`turn_complete.checkpointId`，失败收尾也要带）
    checkpoint_id: Option<String>,
    /// 首个思考增量的时刻（`thinkingStartedAt`）
    thinking_started_at: Option<f64>,
    /// 思考时长（`thinkingMs`，一个回合只结算一次）
    thinking_ms: Option<f64>,
    /// 溢出降级档位（`agent-loop.ts` 的 `escalation`）：0 未处理 → 3 已全量压缩。
    /// 到 3 之后再溢出就直接失败，不重复压缩。
    escalation: u8,
    /// 上一轮还没等到 `recordUsage` 的 roundId：重发前要发 `retracted` 用量撤回
    /// （↔ `AgentRuntime.pendingUsageRoundId` + `retractPendingUsage`）。
    pending_round: Option<String>,
    /// 计划新鲜度计数（`runtime.ts` 的 mutationsSincePlanCheck 等字段）
    plan: crate::plan_freshness::PlanFreshness,
    /// 收尾同步闸本回合是否已经拦过（Node 的 `stopHookActive`）
    plan_gate_blocked: bool,
    /// `turn_stop` 连续拦截次数（Node 的 `turnStopBlocks`，硬上限防死循环）
    turn_stop_blocks: u32,
}

/// 当前轮次的半截回答：正文 / 思考增量累加，按 Node 的 1s / 2KB 闸门落盘。
struct PartialDraft {
    turn_id: String,
    round: u32,
    content: String,
    reasoning: String,
    last_write_at: f64,
    last_length: usize,
}

impl PartialDraft {
    fn length(&self) -> usize {
        utf16_len(&self.content) + utf16_len(&self.reasoning)
    }
}

/// JS 的 `String#length`：UTF-16 码元数（`chars().count()` 会把增补平面算成一个）。
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `startPartialRound`：每轮模型调用开始时重置检查点，上一轮没清的先清掉。
fn start_partial_round(log: &mut SessionLog<'_>, state: &mut TurnState, turn_id: &str) {
    if state.partial.is_some() {
        finish_partial_round(log, state);
    }
    // `onRoundStart` 同时重置思考计时：每轮独立结算 thinkingMs
    state.thinking_started_at = None;
    state.thinking_ms = None;
    state.partial_round += 1;
    state.partial = Some(PartialDraft {
        turn_id: turn_id.to_owned(),
        round: state.partial_round,
        content: String::new(),
        reasoning: String::new(),
        last_write_at: 0.0,
        last_length: 0,
    });
}

/// `appendPartialDelta`：累加增量，满足「距上次写 >= 1s 或增长 >= 2048」才落盘。
fn append_partial_delta(
    now: f64,
    log: &mut SessionLog<'_>,
    state: &mut TurnState,
    reasoning: bool,
    delta: &str,
) {
    let Some(draft) = state.partial.as_mut() else {
        return;
    };
    if delta.is_empty() {
        return;
    }
    if reasoning {
        draft.reasoning.push_str(delta);
    } else {
        draft.content.push_str(delta);
    }
    let length = draft.length();
    // 1s / 2KB 节流：足够覆盖崩溃丢字窗口，又不会把每个 delta 都写盘
    if now - draft.last_write_at < 1_000.0 && length.saturating_sub(draft.last_length) < 2_048 {
        return;
    }
    draft.last_write_at = now;
    draft.last_length = length;

    let mut payload = meow_session::json::JsObject::new();
    payload.set(
        "turnId",
        meow_session::json::JsValue::from(draft.turn_id.as_str()),
    );
    payload.set(
        "round",
        meow_session::json::JsValue::number(f64::from(draft.round)),
    );
    payload.set(
        "content",
        meow_session::json::JsValue::from(draft.content.as_str()),
    );
    if !draft.reasoning.is_empty() {
        payload.set(
            "reasoning",
            meow_session::json::JsValue::from(draft.reasoning.as_str()),
        );
    }
    // 半截文本是尽力而为的检查点：写失败不能打断回合
    let _ = log
        .store_mut()
        .write_partial(&meow_session::json::JsValue::Object(payload));
}

/// `finishPartialRound`：这一轮已经完整落盘，删掉临时检查点。
fn finish_partial_round(log: &mut SessionLog<'_>, state: &mut TurnState) {
    if state.partial.take().is_some() {
        let _ = log.store_mut().clear_partial();
    }
}

/// `finalizePartial`：回合异常 / 中止时把已收到的半截文本补成 assistant 消息，再清检查点。
fn finalize_partial(log: &mut SessionLog<'_>, state: &mut TurnState) {
    let Some(draft) = state.partial.take() else {
        return;
    };
    if draft.content.trim().is_empty() && draft.reasoning.trim().is_empty() {
        let _ = log.store_mut().clear_partial();
        return;
    }
    let mut message = serde_json::Map::new();
    message.insert("role".to_owned(), Value::from("assistant"));
    message.insert("content".to_owned(), Value::from(draft.content));
    if !draft.reasoning.is_empty() {
        message.insert("reasoning".to_owned(), Value::from(draft.reasoning));
    }
    if log
        .assistant_message(&to_js(&Value::Object(message)))
        .is_ok()
    {
        let _ = log.flush();
    }
    let _ = log.store_mut().clear_partial();
}

/// `meow-context` 的缓存状态 → 事件层的状态。
fn cache_state(state: meow_context::cache_diagnostics::CacheState) -> CacheState {
    use meow_context::cache_diagnostics::CacheState as Source;
    match state {
        Source::Warm => CacheState::Warm,
        Source::Cold => CacheState::Cold,
        Source::Evicted => CacheState::Evicted,
        Source::Unsupported => CacheState::Unsupported,
        Source::Unknown => CacheState::Unknown,
    }
}

/// `turn_complete.files`：把回合累计的改动映射成事件载荷（空则不带）。
fn turn_file_stats(state: &TurnState) -> Option<Vec<meow_events::TurnFileChangeStat>> {
    if state.files.is_empty() {
        return None;
    }
    Some(
        state
            .files
            .iter()
            .map(|(path, added, removed)| meow_events::TurnFileChangeStat {
                path: path.clone(),
                added: meow_events::JsNumber::from(*added as f64),
                removed: meow_events::JsNumber::from(*removed as f64),
            })
            .collect(),
    )
}

/// 断流重连：每次重连前的等待（`agent-loop.ts:128`）。最后一档 30s 用来熬过
/// 短暂的网络抖动；次数仍保持 Node 录制里的 5 次上限（事件里的分母不变）。
const RECONNECT_DELAYS_MS: [f64; 5] = [2_000.0, 4_000.0, 8_000.0, 16_000.0, 30_000.0];
const MAX_RECONNECT_ATTEMPTS: usize = 5;

/// 断流是否值得同服务商重连（`agent-loop.ts:36-43`）。
///
/// 429/5xx 交给降级链，不在这里连撞同一个端点；这里只接超时和传输层中断
/// （缺终止帧、error 帧、fetch 失败、套接字断开）。
fn is_reconnectable_stream_error(error: &meow_providers::net::NetError) -> bool {
    use meow_providers::net::NetError;
    if matches!(error, NetError::Aborted) {
        return false;
    }
    if matches!(
        error,
        NetError::ResponseTimeout { .. }
            | NetError::StreamStalled { .. }
            | NetError::NoProgress { .. }
    ) {
        return true;
    }
    let message = error.to_string().to_lowercase();
    [
        "model stream ended before completion",
        "model response failed",
        "fetch failed",
        "network",
        "socket",
        "econn",
        "etimedout",
        "terminated",
        "other side closed",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// 上游把「思考吃满输出预算、正文为空」当成普通错误返回（常见于中转/网关），
/// 语义上等同 Claude Code 的 `max_output_tokens`。只匹配明确的空回复措辞，
/// 避免把 max_tokens 参数校验错误（too large / too small）当成输出上限。
fn is_empty_reasoning_output_limit(error: &meow_providers::net::NetError) -> bool {
    let message = error.to_string().to_lowercase();
    let empty_hint = message.contains("empty reply")
        || message.contains("answered nothing")
        || message.contains("no visible response")
        || message.contains("spent on reasoning");
    let budget_hint = message.contains("max_tokens")
        || message.contains("output token")
        || message.contains("output limit")
        || message.contains("limit was")
        || message.contains("cut at its length");
    let reasoning_hint = message.contains("reasoning") || message.contains("thinking");
    // 只认「空回复 + 输出预算/思考」的组合：避免把 curl 的
    // "Empty reply from server" 或 max_tokens 参数校验错误当成输出上限。
    (empty_hint && (budget_hint || reasoning_hint))
        || (message.contains("cut at its length") && (reasoning_hint || budget_hint))
}

/// 输出被 max_tokens 截断后的自动续写次数（对齐 Claude Code 的 3 次）。
const MAX_OUTPUT_LIMIT_RECOVERIES: u32 = 3;
/// `turn_stop` 连续拦截上限（`agent-loop.ts` 的 `MAX_TURN_STOP_BLOCKS`）。
const MAX_TURN_STOP_BLOCKS: u32 = 3;
/// 计划模式下禁止派发子 Agent（↔ `planModeRejection("task")`）。
const TASK_PLAN_MODE_REJECTION: &str = "Tool task blocked: plan mode only allows writing plan documents under plans/. Do not run commands, spawn subagents, or modify other files; finish the plan document and wait for the user to confirm it.";
/// 首次撞输出上限后，本回合后续请求升到的输出上限；仍受上下文窗口 clamp。
const ESCALATED_OUTPUT_TOKENS: f64 = 64_000.0;
const OUTPUT_LIMIT_RESUME_NOTE: &str = "[meowcode] Output token limit hit. Resume directly — no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened. Break remaining work into smaller pieces.";
const OUTPUT_TRUNCATED_NOTE: &str =
    "Response truncated: the model reached its output token limit. Send \"continue\" to resume.";
/// 上游把「思考吃满预算、正文为空」当错误返回且续写也救不回来时的收尾文案。
const OUTPUT_LIMIT_EMPTY_NOTE: &str = "The model spent its entire output budget on reasoning and returned no answer. Raise the model's max output tokens or lower its reasoning effort, then retry.";
const TRUNCATED_TOOL_OUTPUT: &str =
    "Tool call not executed: the model response was truncated by the output token limit.";
const TRUNCATED_TOOL_NOTE: &str =
    "Response truncated during a tool call; nothing was executed. Please retry.";
/// 故障转移墙钟预算（↔ `provider-fallback.ts` 的 `FAILOVER_WALL_CLOCK_MS`）。
const FAILOVER_WALL_CLOCK_MS: u64 = 45_000;

/// 可重试的服务商故障分类（↔ `provider-error.ts` 的 `kindForStatus`）。
fn failover_reason(error: &meow_providers::net::NetError) -> Option<&'static str> {
    use meow_providers::net::NetError;
    match error {
        NetError::Transport(_)
        | NetError::ResponseTimeout { .. }
        | NetError::StreamStalled { .. }
        | NetError::NoProgress { .. } => Some("timeout"),
        NetError::Request { status, .. } => match status {
            408 => Some("timeout"),
            429 => Some("rate_limit"),
            500 | 502 | 503 | 504 | 529 => Some("server"),
            _ => None,
        },
        NetError::Aborted | NetError::Replay(_) => None,
    }
}

/// `{ ...provider, maxTokens: Math.max(provider.maxTokens ?? 0, 64000) }`。
fn escalated_provider(provider: &Value) -> Value {
    let mut next = provider.clone();
    if let Value::Object(object) = &mut next {
        let current = object
            .get("maxTokens")
            .map(meow_context::js::to_number)
            .unwrap_or(0.0);
        // JS 的 number 没有整数/浮点之分：64000 不能写成 `64000.0`。
        object.insert(
            "maxTokens".to_owned(),
            Value::Number(serde_json::Number::from(
                current.max(ESCALATED_OUTPUT_TOKENS) as i64,
            )),
        );
    }
    next
}

/// 输出上限恢复（`agent-loop.ts:296-302`）：返回 `true` = 还能续写并已注入衔接提示。
fn recover_output_limit(
    log: &mut SessionLog<'_>,
    messages: &mut Vec<Value>,
    escalated: &mut bool,
    recoveries: &mut u32,
) -> Result<bool, String> {
    if *recoveries >= MAX_OUTPUT_LIMIT_RECOVERIES {
        return Ok(false);
    }
    *recoveries += 1;
    *escalated = true;
    log.store_mut()
        .append_context_note(OUTPUT_LIMIT_RESUME_NOTE, "output-limit")
        .map_err(|error| error.to_string())?;
    messages.push(json!({ "role": "user", "content": OUTPUT_LIMIT_RESUME_NOTE }));
    Ok(true)
}

/// 新回合开始时的计划维护（`retireFinishedPlan` + `ensurePlanContext`）。
///
/// 返回需要补进本轮消息尾部的注记：Rust 的 `history_messages` 不投影 `context_note`，
/// 落盘之外还要把正文放进本回合的 `messages`，模型才看得到。
fn turn_start_plan_notes(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    plan: &TurnPlan,
) -> Vec<String> {
    let steps = {
        let entries = log.store().entries();
        crate::plan_freshness::latest_plan_steps(entries)
    };
    let Some(steps) = steps.filter(|steps| !steps.is_empty()) else {
        return Vec::new();
    };

    // 上一份清单全部终结：归档并清空，避免新任务在旧表上追加。
    if crate::plan_freshness::all_finished(&steps) {
        if let Err(error) = log
            .store_mut()
            .append_context_note(crate::plan_freshness::RETIRE_NOTE, "plan")
        {
            eprintln!("[meow-core] failed to append the plan archive note: {error}");
            return Vec::new();
        }
        let _ = log
            .store_mut()
            .append_plan(&meow_session::json::JsValue::Array(Vec::new()), None);
        if let Err(error) = log.store_mut().flush() {
            eprintln!("[meow-core] failed to flush the plan archive: {error}");
        }
        host.emit(events::plan_updated(&plan.session_id, Vec::new(), None));
        return vec![crate::plan_freshness::RETIRE_NOTE.to_owned()];
    }

    // 压缩 / 裁剪后历史里看不到计划：补一条快照注记（同一版本只落一次）。
    let visible =
        plan.messages.iter().any(
            |message| match message.get("role").and_then(Value::as_str) {
                Some("tool") => message.get("name").and_then(Value::as_str) == Some("update_plan"),
                Some("user") => {
                    message
                        .get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|content| {
                            content.starts_with(crate::plan_freshness::PLAN_CONTEXT_PREFIX)
                        })
                }
                _ => false,
            },
        );
    if visible {
        return Vec::new();
    }
    let rendered = crate::plan_freshness::plan_context_note(&steps);
    let stored = {
        let entries = log.store().entries();
        crate::plan_freshness::latest_stored_plan_note(entries)
    };
    if stored.as_deref() != Some(rendered.as_str()) {
        if let Err(error) = log
            .store_mut()
            .append_context_note(rendered.clone(), "plan")
        {
            eprintln!("[meow-core] failed to append the plan context note: {error}");
        } else if let Err(error) = log.store_mut().flush() {
            eprintln!("[meow-core] failed to flush the plan context note: {error}");
        }
    }
    vec![rendered]
}

fn complete(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    plan: &TurnPlan,
    state: &mut TurnState,
    checkpoint_id: &str,
) -> TurnOutcome {
    // `runPrompt` 的 finally：成功回合的草稿早已收掉，这里只兜底
    finalize_partial(log, state);
    let response_ms = (host.now_ms() - state.loop_started_at).max(0.0);
    let first_token_ms = state
        .first_delta_at
        .map(|at| (at - state.loop_started_at).max(0.0));
    let metrics = match (first_token_ms, state.last_speed) {
        (Some(first), Some(speed)) => json!({
            "responseMs": response_ms,
            "firstTokenMs": first,
            "tokensPerSecond": speed,
            "turnId": plan.turn_id,
            "status": "completed",
        }),
        (Some(first), None) => json!({
            "responseMs": response_ms,
            "firstTokenMs": first,
            "turnId": plan.turn_id,
            "status": "completed",
        }),
        (None, _) => json!({
            "responseMs": response_ms,
            "turnId": plan.turn_id,
            "status": "completed",
        }),
    };
    let _ = log.metrics(&to_js(&metrics));
    let _ = log.turn_end(&plan.turn_id, "completed", None);
    tick_compaction_quality(host, log, plan);
    let _ = log.flush();

    let duration_ms = host.now_ms() - state.started_at;
    let ended_at = host.now_iso();
    host.emit(events::turn_complete(
        &plan.session_id,
        TurnStatus::Completed,
        &plan.turn_id,
        duration_ms,
        &ended_at,
        Some(state.totals.into_totals()),
        turn_file_stats(state),
        Some(checkpoint_id),
        false,
    ));
    TurnOutcome {
        status: "completed",
        error: None,
        tool_calls: state.tool_calls,
    }
}

fn fail(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    plan: &TurnPlan,
    state: &mut TurnState,
    message: String,
) -> TurnOutcome {
    host.emit(meow_events::MeowEvent::new(
        meow_events::EventPayload::ErrorEvent(meow_events::ErrorEvent {
            session_id: plan.session_id.clone(),
            message: message.clone(),
        }),
    ));
    // 异常 / 中止：先把已收到的半截文本补成 assistant 消息，再落 turn_end
    finalize_partial(log, state);
    let _ = log.turn_end(&plan.turn_id, "error", Some(&message));
    tick_compaction_quality(host, log, plan);
    let _ = log.flush();
    let duration_ms = host.now_ms() - state.started_at;
    let ended_at = host.now_iso();
    // `turnUsage` 只在真有用量时带（`runtime.ts:4026` 的真值判断）
    let used = state.totals.input
        + state.totals.output
        + state.totals.cache_read
        + state.totals.cache_write
        > 0;
    host.emit(events::turn_complete(
        &plan.session_id,
        TurnStatus::Error,
        &plan.turn_id,
        duration_ms,
        &ended_at,
        if used {
            Some(state.totals.into_totals())
        } else {
            None
        },
        turn_file_stats(state),
        state.checkpoint_id.as_deref(),
        false,
    ));
    TurnOutcome {
        status: "error",
        error: Some(message),
        tool_calls: state.tool_calls,
    }
}

/// 用户中止：Node 的 `finishTurn` 在 abort 分支里 `status = "aborted"`、**不发 error 事件**，
/// 半截 assistant 落盘、未决实时用量撤回、`turn_complete` 仍带统计。
fn abort(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    plan: &TurnPlan,
    state: &mut TurnState,
) -> TurnOutcome {
    if let Some(round) = state.pending_round.take() {
        host.emit(compaction_hook::retracted_usage_event(
            &plan.session_id,
            &round,
        ));
    }
    finalize_partial(log, state);
    let _ = log.turn_end(&plan.turn_id, "aborted", None);
    tick_compaction_quality(host, log, plan);
    let _ = log.flush();
    let duration_ms = host.now_ms() - state.started_at;
    let ended_at = host.now_iso();
    let used = state.totals.input
        + state.totals.output
        + state.totals.cache_read
        + state.totals.cache_write
        > 0;
    host.emit(events::turn_complete(
        &plan.session_id,
        TurnStatus::Aborted,
        &plan.turn_id,
        duration_ms,
        &ended_at,
        if used {
            Some(state.totals.into_totals())
        } else {
            None
        },
        turn_file_stats(state),
        state.checkpoint_id.as_deref(),
        false,
    ));
    TurnOutcome {
        status: "aborted",
        error: None,
        tool_calls: state.tool_calls,
    }
}

/// `mapSubagentStatus`（`runtime.ts:7459`）：子回合终态 → 子 Agent 索引状态。
pub fn map_subagent_status(turn_status: &str, parent_aborted: bool) -> SubagentStatus {
    // 子 Agent 已完整结束时不因父回合随后停止而误报中止
    if turn_status == "completed" {
        return SubagentStatus::Completed;
    }
    if parent_aborted || turn_status == "aborted" {
        return SubagentStatus::Aborted;
    }
    if turn_status == "interrupted" {
        return SubagentStatus::Interrupted;
    }
    SubagentStatus::Failed
}

/// `completeSubagent` 结算时用到的可观测结果（模型已经跑完）。
struct ChildSettlement<'a> {
    report: &'a str,
    usage: Option<UsageSummary>,
    error: Option<&'a str>,
    turn_status: &'a str,
    started_at_ms: f64,
    observations: &'a governance::ChildObservations,
}

/// `runSubagentTask` 的子回合执行上下文（`run_child_agent` 的入参；参数多，收进结构体）。
pub struct ChildRun<'a> {
    pub dispatch: &'a TaskDispatch,
    pub child_store: &'a mut SessionStore,
    pub messages: Vec<Value>,
    pub role: &'a SubagentRoleConfig,
    pub child_dir: &'a Path,
    pub call_id: &'a str,
    pub agent_type: &'a str,
    pub started_at_ms: f64,
}

/// `completeSubagent`（`runtime.ts:6560-6700`）：契约角色 → 宿主校验结果 → 治理门禁推进 →
/// `child_result` 条目/事件 → `subagent` 完成条目 → `subagent_completed` → 回执。
///
/// 前台派发与 `task mode="resume"` 共用这一段；差别只在子回合怎么跑、报告从哪来。
fn settle_subagent_run(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    plan: &TurnPlan,
    dispatch: &TaskDispatch,
    call_id: &str,
    agent_type: &str,
    settlement: ChildSettlement<'_>,
) -> Result<TaskResult, String> {
    let ChildSettlement {
        report,
        usage,
        error,
        turn_status,
        started_at_ms,
        observations,
    } = settlement;
    let status = map_subagent_status(turn_status, host.aborted());

    // 契约角色 → 宿主校验结果 → 治理门禁推进 → child_result 条目/事件。
    let child_result =
        governance::build_child_result(agent_type, report, turn_status, error, observations);
    let mut gate_message = None;
    if child_result.is_some() {
        let mut outcome = None;
        if let Some(governance) = host.governance() {
            if governance.active() {
                if let Some(result) = child_result.as_ref() {
                    outcome = Some(governance.apply_child_gate(meow_workflow::ChildGateInput {
                        lane_id: dispatch.lane_id.clone(),
                        role: agent_type.to_owned(),
                        agent_id: dispatch.agent_id.clone(),
                        child_result: result.clone(),
                    }));
                }
            }
        }
        if let Some(outcome) = outcome {
            gate_message = Some(outcome.message.clone());
            if outcome.verdict != meow_workflow::GateVerdict::None {
                if let (Some(lane_id), Some(gate_id)) =
                    (outcome.lane_id.as_deref(), outcome.gate_id.as_deref())
                {
                    if let Err(error) = log
                        .store_mut()
                        .append_gate_report(&governance::gate_report_entry(
                            lane_id,
                            gate_id,
                            outcome.verdict,
                            &dispatch.agent_id,
                            &outcome.message,
                        ))
                        .and_then(|_| log.flush())
                    {
                        return Err(error.to_string());
                    }
                    host.emit(governance::gate_event(
                        &plan.session_id,
                        lane_id,
                        gate_id,
                        outcome.verdict,
                        Some(&dispatch.agent_id),
                        &outcome.message,
                    ));
                    if let Some(governance) = host.governance() {
                        if let Some(snapshot) = governance.snapshot() {
                            host.emit(governance::roadmap_event(&plan.session_id, &snapshot));
                        }
                    }
                }
            }
        }
        if let Some(result) = child_result.as_ref() {
            if let Err(error) = log
                .store_mut()
                .append_child_result(&governance::child_result_entry(
                    &dispatch.agent_id,
                    call_id,
                    agent_type,
                    result,
                ))
                .and_then(|_| log.flush())
            {
                return Err(error.to_string());
            }
            host.emit(governance::child_result_event(
                &plan.session_id,
                &dispatch.agent_id,
                call_id,
                agent_type,
                result,
            ));
        }
    }

    let ended_at = host.now_iso();
    let duration_ms = (host.now_ms() - started_at_ms).max(0.0) as u64;

    let mut finished = JsObject::new();
    finished.set("agentId", JsValue::from(dispatch.agent_id.as_str()));
    finished.set("callId", JsValue::from(call_id));
    finished.set("description", JsValue::from(dispatch.description.as_str()));
    if let Some(agent_type) = dispatch.agent_type.as_deref() {
        finished.set("agentType", JsValue::from(agent_type));
    }
    finished.set("background", JsValue::from(dispatch.background));
    finished.set("status", JsValue::from(subagent_status_str(status)));
    finished.set("startedAt", JsValue::from(dispatch.started_at.as_str()));
    finished.set("endedAt", JsValue::from(ended_at.as_str()));
    finished.set("durationMs", JsValue::from(duration_ms as f64));
    if let Some(error) = error.filter(|error| !error.is_empty()) {
        finished.set("error", JsValue::from(error));
    }
    if let Some(usage) = usage.as_ref() {
        finished.set("usage", usage_value(usage));
    }
    log.store_mut()
        .append_subagent(&JsValue::Object(finished))
        .and_then(|_| log.flush())
        .map_err(|error| error.to_string())?;

    host.emit(task::subagent_completed_event(
        &plan.session_id,
        call_id,
        dispatch,
        status,
        report,
        error,
        &ended_at,
        duration_ms,
        usage.clone(),
    ));
    if host.hooks_enabled() {
        let mut event = json!({
            "hook": "subagent_stop",
            "sessionId": plan.session_id,
            "agentId": dispatch.agent_id,
        });
        if let Some(object) = event.as_object_mut() {
            if let Some(agent_type) = dispatch.agent_type.as_deref() {
                object.insert("agentType".to_owned(), Value::from(agent_type));
            }
            object.insert(
                "description".to_owned(),
                Value::from(dispatch.description.as_str()),
            );
            let status_text = match status {
                SubagentStatus::Completed => "completed",
                SubagentStatus::Failed => "failed",
                _ => "aborted",
            };
            object.insert("status".to_owned(), Value::from(status_text));
            if let Some(error) = error.filter(|error| !error.is_empty()) {
                object.insert("error".to_owned(), Value::from(error));
            }
            object.insert("durationMs".to_owned(), Value::from(duration_ms as f64));
        }
        let _ = host.run_hook("subagent_stop", event);
    }

    // 契约角色的校验结果与门禁消息随报告一起回给父级模型（extraParts，顺序同 Node）。
    let mut extras = Vec::new();
    if let Some(result) = child_result.as_ref() {
        extras.push(governance::render_child_result(result));
    }
    if let Some(message) = gate_message.as_deref() {
        extras.push(format!("[workflow] {message}"));
    }
    let mut result = match status {
        SubagentStatus::Completed => {
            completed_receipt_with_extras(report, &dispatch.agent_id, &extras)
        }
        SubagentStatus::Aborted => task::aborted_receipt(),
        _ => task::failed_run_receipt(error, report),
    };
    if let Some(usage) = usage {
        result = result.with_usage(usage);
    }
    Ok(result)
}

/// 子 Agent 的 `allowedTools` 门禁包装（Node `toolAllowed`）：模型仍可能从历史里点出
/// 角色白名单之外的工具，执行面必须按角色目录拒绝，而不是交给宿主执行器。
struct AllowedToolsRunner<'a> {
    inner: &'a dyn ToolRunner,
    allowed: Vec<String>,
    available: Vec<String>,
    deny_host_writes: bool,
    scope: Option<ChildToolScope>,
}

impl AllowedToolsRunner<'_> {
    fn denied(&self, name: &str) -> crate::tools::ToolOutcome {
        let mut lines = vec![
            "Tool call rejected (unavailable).".to_owned(),
            format!("Tool: {name}"),
            "Reason: not enabled for agent profile \"subagent\"".to_owned(),
            "Fix: pick a tool from the list below, or call tool_search to discover deferred tools. Do not retry the same unavailable name.".to_owned(),
        ];
        if !self.available.is_empty() {
            let shown: Vec<&str> = self.available.iter().take(20).map(String::as_str).collect();
            let suffix = if self.available.len() > shown.len() {
                ", …"
            } else {
                ""
            };
            lines.push(format!("Available now: {}{suffix}", shown.join(", ")));
        }
        crate::tools::ToolOutcome::text(lines.join("\n"), false)
    }

    fn allows(&self, name: &str) -> bool {
        self.allowed.iter().any(|tool| tool == name)
    }
}

impl ToolRunner for AllowedToolsRunner<'_> {
    fn is_parallel_safe(&self, name: &str) -> bool {
        self.allows(name) && self.inner.is_parallel_safe(name)
    }

    fn execute(&self, call: &ToolCallInput) -> crate::tools::ToolOutcome {
        if !self.allows(&call.name) {
            return self.denied(&call.name);
        }
        if let Some(scope) = &self.scope {
            self.inner.execute_child_with_scope(call, scope)
        } else {
            self.inner.execute_child(call, self.deny_host_writes)
        }
    }

    fn take_approval_records(&self) -> Vec<crate::tools::ApprovalLogRecord> {
        self.inner.take_approval_records()
    }

    fn mark_approved(&self, call_id: &str) {
        self.inner.mark_approved(call_id);
    }

    fn execute_sandbox_override(
        &self,
        call: &ToolCallInput,
        bypass: bool,
    ) -> crate::tools::ToolOutcome {
        if !self.allows(&call.name) {
            return self.denied(&call.name);
        }
        self.inner
            .execute_sandbox_override_child(call, bypass, self.deny_host_writes)
    }

    fn should_abort(&self) -> bool {
        self.inner.should_abort()
    }
}

fn tool_definition_names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .filter_map(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// 跑子回合并结算（前台派发与续聊共用的后半段）。
async fn run_child_agent(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    runner: &dyn ToolRunner,
    plan: &TurnPlan,
    state: &mut TaskState,
    config: &TaskConfig,
    run: ChildRun<'_>,
) -> Result<TaskResult, String> {
    let dispatch = run.dispatch;
    let parent_session_id = plan.session_id.clone();
    let agent_type = Some(run.agent_type);
    let scoped = |event: Value| {
        with_child_hook_scope(event, &parent_session_id, &dispatch.agent_id, agent_type)
    };
    // 子 runtime 同样跑插件 hook（Node `createSubagentRuntime` 传入 plugins + hookScope）。
    let mut child_prompt = dispatch.prompt.clone();
    if let Some(hook) = host.run_hook(
        "prompt_submit",
        scoped(json!({
            "hook": "prompt_submit",
            "sessionId": dispatch.agent_id,
            "text": child_prompt,
        })),
    ) {
        if let Some(rewritten) = hook.get("text").and_then(Value::as_str) {
            child_prompt = rewritten.to_owned();
        }
        if hook.get("block").and_then(Value::as_bool) == Some(true) {
            let reason = hook
                .get("reason")
                .and_then(Value::as_str)
                .map(|reason| format!("Prompt blocked by plugin: {reason}"))
                .unwrap_or_else(|| "Prompt blocked by plugin.".to_owned());
            return Err(reason);
        }
    }
    // 子 Agent 的 turn id 在 `child.prompt` 开头生成（`runPrompt` 的第一条 randomUUID）。
    let child_turn_id = host.next_uuid();
    let mut child_messages = run.messages;
    if let Some(hook) = host.run_hook(
        "context_inject",
        scoped(json!({
            "hook": "context_inject",
            "sessionId": dispatch.agent_id,
            "turnId": child_turn_id,
            "text": child_prompt,
            "phase": "turn_start",
        })),
    ) {
        for note in hook
            .get("notes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(note) = note.as_str().filter(|note| !note.trim().is_empty()) {
                let _ = run
                    .child_store
                    .append_context_note(note.to_owned(), "plugin");
                child_messages.push(json!({ "role": "user", "content": note }));
            }
        }
    }
    let child_plan = TurnPlan {
        session_id: dispatch.agent_id.clone(),
        turn_id: child_turn_id,
        text: child_prompt,
        // 子 Agent 的回合由 `task` 派发，不是排队项
        queue_id: None,
        provider: run.role.provider.clone(),
        messages: child_messages,
        tools: run.role.tools.clone(),
        approval_mode: run.role.approval_mode.clone(),
        workspace: plan.workspace.clone(),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let child_config = TaskConfig {
        profile_name: config.profile_name.clone(),
        max_foreground: config.max_foreground,
        budget: state.budget.saturating_sub(1),
        max_depth: config.max_depth,
        depth: config.depth + 1,
        sessions_dir: run.child_dir.to_string_lossy().into_owned(),
        trace_id: config.trace_id.clone(),
        allowed_roles: config.allowed_roles.clone(),
        plan_steps: Vec::new(),
    };
    let meta = AgentEventMeta {
        agent_id: Some(dispatch.agent_id.clone()),
        parent_session_id: Some(plan.session_id.clone()),
        agent_description: Some(dispatch.description.clone()),
    };

    // 子 Agent 的宿主观测（文件改动 / 命令起止对）：门禁判定只吃宿主看到的事实。
    let observations = std::rc::Rc::new(std::cell::RefCell::new(
        governance::ChildObservations::default(),
    ));
    state.live_foreground += 1;
    let child_cancel = host.child_cancel(&dispatch.agent_id);
    let child_steer = host.child_steer(&dispatch.agent_id);
    let child_tools = tool_definition_names(&child_plan.tools);
    let child_runner = AllowedToolsRunner {
        inner: runner,
        allowed: child_tools.clone(),
        available: child_tools,
        deny_host_writes: run.role.deny_host_writes,
        scope: Some(ChildToolScope {
            session_id: dispatch.agent_id.clone(),
            meta: meta.clone(),
            deny_host_writes: run.role.deny_host_writes,
            cancel: child_cancel.clone(),
        }),
    };
    let child_outcome = {
        let mut child_host = SubagentHost {
            inner: &mut *host,
            meta,
            agent_type: Some(run.agent_type.to_owned()),
            task_config: Some(child_config),
            observations: observations.clone(),
            cancel: child_cancel,
            steer: child_steer,
        };
        let mut child_log = SessionLog::new(run.child_store);
        let _ = child_host.run_hook(
            "turn_start",
            json!({
                "hook": "turn_start",
                "sessionId": child_plan.session_id,
                "turnId": child_plan.turn_id,
                "text": child_plan.text,
            }),
        );
        let outcome = Box::pin(run_turn(
            &mut child_host,
            &mut child_log,
            &child_runner,
            &child_plan,
        ))
        .await;
        let _ = child_host.run_hook(
            "turn_end",
            json!({
                "hook": "turn_end",
                "sessionId": child_plan.session_id,
                "turnId": child_plan.turn_id,
                "status": outcome.status,
                "error": outcome.error,
            }),
        );
        // 还没轮到的插话：按 Node 的 `subagent_steer_dropped` 收尾。
        let reason = if outcome.status == "aborted" {
            meow_events::SteerDropReason::Aborted
        } else {
            meow_events::SteerDropReason::Completed
        };
        for steer in child_host.take_steer_messages() {
            child_host.steer_dropped(&steer, reason);
        }
        outcome
    };
    host.child_finished(&dispatch.agent_id);
    state.live_foreground = state.live_foreground.saturating_sub(1);

    let (report, usage) = child_report_and_usage(run.child_store);
    settle_subagent_run(
        host,
        log,
        plan,
        dispatch,
        run.call_id,
        run.agent_type,
        ChildSettlement {
            report: &report,
            usage,
            error: child_outcome.error.as_deref(),
            turn_status: child_outcome.status,
            started_at_ms: run.started_at_ms,
            observations: &observations.borrow(),
        },
    )
}

/// `startSubagentResume` 的前半段：守卫 → 子转录 → 恢复 → 运行条目 → `subagent_resumed`。
///
/// 顺序与 Node 一致（影响条目 id 与文件字节）：`resumePrecheck` → `loadOwnedSubagentStore`
/// → `child.switchSession`（恢复未闭合回合）→ `setApprovalMode`（子会话 settings）→
/// `appendSubagent(running)` → emit `subagent_resumed`。失败时返回 Node 的原始错误文案。
pub struct ResumeStart {
    pub dispatch: TaskDispatch,
    pub child_store: SessionStore,
    pub role: SubagentRoleConfig,
    pub messages: Vec<Value>,
    pub child_dir: PathBuf,
}

pub fn begin_subagent_resume(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    plan: &TurnPlan,
    config: &TaskConfig,
    mut dispatch: TaskDispatch,
) -> Result<ResumeStart, String> {
    let summaries = log.store().subagents();
    if let Err(error) = task::resume_precheck(&summaries, false, &dispatch.agent_id) {
        return Err(error.message().to_owned());
    }
    let child_dir = Path::new(&config.sessions_dir)
        .join("subagents")
        .join(&plan.session_id);
    let child_path = child_dir.join(format!("{}.jsonl", dispatch.agent_id));
    let mut child_store = host
        .load_subagent_store(&child_path)
        .map_err(|_| task::ResumeError::NotFound.message().to_owned())?;
    let header = task::resume_header(child_store.entries(), &plan.session_id)
        .map_err(|error| error.message().to_owned())?;

    // `child.switchSession(filePath)`：先收尾上次进程留下的半截回合，再续聊。
    if let Err(error) = host.recover_subagent_store(&mut child_store) {
        let _ = child_store.close();
        return Err(error.to_string());
    }
    let mut role = host
        .subagent_role_config(&header.agent_type)
        .or_else(|| host.subagent_role_config("general"))
        .ok_or_else(|| {
            format!(
                "agent_type \"{}\" is not wired in this runtime.",
                header.agent_type
            )
        })?;
    if let Some(provider_id) = dispatch
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if let Some(provider) = host.resolve_subagent_provider(provider_id) {
            role.provider = provider;
        }
    }
    apply_reasoning_effort(&mut role.provider, dispatch.reasoning_effort.as_deref());

    // `setApprovalMode`：子会话 settings（approvalMode / providerId / model）。
    let mut settings = JsObject::new();
    settings.set("approvalMode", JsValue::from(role.approval_mode.as_str()));
    settings.set(
        "providerId",
        JsValue::from(provider_field(&role.provider, "id")),
    );
    settings.set(
        "model",
        JsValue::from(provider_field(&role.provider, "model")),
    );
    if let Err(error) = child_store
        .append_session_settings(&JsValue::Object(settings))
        .and_then(|_| child_store.flush())
    {
        let _ = child_store.close();
        return Err(error.to_string());
    }

    let started_at = host.now_iso();
    dispatch.started_at = started_at.clone();
    dispatch.description = header.description.clone();
    dispatch.agent_type = Some(header.agent_type.clone());

    if let Err(error) = log
        .store_mut()
        .append_subagent(&task::resume_running_entry(
            &header,
            &dispatch.agent_id,
            dispatch.background,
            &started_at,
        ))
        .and_then(|_| log.flush())
    {
        let _ = child_store.close();
        return Err(error.to_string());
    }
    host.emit(task::subagent_resumed_event(
        &plan.session_id,
        &header.call_id,
        &dispatch,
        &dispatch.prompt,
    ));

    let messages = std::iter::once(json!({
        "role": "system",
        "content": role.system_prompt,
    }))
    .chain(crate::compaction_hook::effective_messages(
        child_store.entries(),
    ))
    .collect();
    Ok(ResumeStart {
        dispatch,
        child_store,
        role,
        messages,
        child_dir,
    })
}

/// `task` 的前台派发与续聊：准入 → 子会话 → 子回合 → 结算回执。
///
/// 只有**父会话落盘失败**才返回 `Err`（交给 [`fail`] 收尾）；准入拒绝、子 Agent 启动失败、
/// 子回合失败都是模型可见的工具结果，回合继续。
#[allow(clippy::too_many_arguments)]
/// 等一个并行前台子 Agent 完成；用户停止时取消它并最多再等 10 秒。
fn wait_parallel_task(
    host: &mut dyn TurnHost,
    started: &StartedTask,
) -> Option<BackgroundCompletion> {
    use std::sync::mpsc::RecvTimeoutError;
    let mut cancelled = false;
    let mut deadline: Option<std::time::Instant> = None;
    loop {
        match started
            .receiver
            .recv_timeout(std::time::Duration::from_millis(200))
        {
            Ok(completion) => return Some(completion),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {
                if host.aborted() {
                    if !cancelled {
                        host.cancel_child_agent(&started.agent_id);
                        cancelled = true;
                        deadline =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(10));
                    } else if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
                    {
                        return None;
                    }
                }
            }
        }
    }
}

/// 同一批多个 `task` 时的前台并行启动结果。
pub enum TaskCallOutcome {
    /// 立即得到工具回执（校验失败 / 查询模式 / 后台派发 / 单任务）。
    Done(crate::tools::ToolOutcome),
    /// 已在线程里启动，父回合等待完成后再回填工具结果。
    Started(StartedTask),
}

pub struct StartedTask {
    pub call: ToolCallInput,
    pub agent_id: String,
    pub started_at_ms: f64,
    pub receiver: std::sync::mpsc::Receiver<BackgroundCompletion>,
    /// `tool_execution_start` 的时刻（仅在有 hook 宿主时）；并行完成时补 `tool_execution_end`。
    pub hook_started_at: Option<f64>,
}

impl TaskCallOutcome {
    /// 非并行路径的调用方只看 Done（`parallel = false` 时不可能拿到 Started）。
    pub fn into_done(self) -> crate::tools::ToolOutcome {
        match self {
            TaskCallOutcome::Done(outcome) => outcome,
            TaskCallOutcome::Started(_) => {
                crate::tools::ToolOutcome::text("Task started in parallel.", true)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_task_call(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    runner: &dyn ToolRunner,
    plan: &TurnPlan,
    config: &TaskConfig,
    state: &mut TaskState,
    call: &ToolCallInput,
    parallel: bool,
) -> Result<TaskCallOutcome, String> {
    let hook_input_value = hook_input(&parse_arguments(&call.arguments));
    let hook_started_at = if host.hooks_enabled() {
        let started_at = host.now_ms();
        let mut event = json!({
            "hook": "tool_execution_start",
            "sessionId": plan.session_id,
            "callId": call.id,
            "tool": call.name,
            "input": hook_input_value.clone(),
            "startedAt": started_at,
        });
        if parallel && let Some(object) = event.as_object_mut() {
            object.insert("parallel".to_owned(), Value::Bool(true));
        }
        let _ = host.run_hook("tool_execution_start", event);
        Some(started_at)
    } else {
        None
    };
    let hook_start = hook_started_at.map(|started_at| (started_at, hook_input_value));
    let mut started = None;
    let outcome = match run_task_call_inner(
        host,
        log,
        runner,
        plan,
        config,
        state,
        call,
        parallel,
        &mut started,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            emit_tool_execution_end(
                host,
                &plan.session_id,
                &call.id,
                &call.name,
                hook_start.as_ref(),
                &error,
                false,
            );
            return Err(error);
        }
    };
    Ok(match started {
        Some(mut started) => {
            started.hook_started_at = hook_started_at;
            TaskCallOutcome::Started(started)
        }
        None => {
            emit_tool_execution_end(
                host,
                &plan.session_id,
                &call.id,
                &call.name,
                hook_start.as_ref(),
                &outcome.output,
                outcome.ok,
            );
            TaskCallOutcome::Done(outcome)
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_task_call_inner(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    runner: &dyn ToolRunner,
    plan: &TurnPlan,
    config: &TaskConfig,
    state: &mut TaskState,
    call: &ToolCallInput,
    parallel: bool,
    started: &mut Option<StartedTask>,
) -> Result<crate::tools::ToolOutcome, String> {
    if host.chat_mode() == "plan" {
        return Ok(crate::tools::ToolOutcome::text(
            TASK_PLAN_MODE_REJECTION,
            false,
        ));
    }
    let args = match task::validate_task_input(&call.arguments) {
        Ok(args) => args,
        Err(error) => {
            return Ok(crate::tools::ToolOutcome::text(
                task::format_invalid_arguments_rejection(&error.reason(), &call.arguments),
                false,
            ));
        }
    };
    // `list` / `wait` / `interrupt` / `stop` 只读会话里的 `subagent` 条目与参数，
    // 不占并发与预算、也不起子回合（`runtime.ts:6987`），先给它们回执。
    if matches!(
        args.mode,
        TaskMode::List | TaskMode::Wait | TaskMode::Interrupt | TaskMode::Stop
    ) {
        return Ok(task_outcome(task_query_receipt(
            host,
            log,
            config,
            plan,
            args.mode,
            args.agent_id.as_deref(),
        )));
    }

    let context = TaskContext {
        parent_goal: Some(plan.text.clone()).filter(|text| !text.trim().is_empty()),
        plan: config.plan_steps.clone(),
        agent_id: String::new(),
        started_at: String::new(),
    };
    let mut dispatch = match task::prepare_task(state, args, &context) {
        TaskPreparation::Dispatch(dispatch) => dispatch,
        TaskPreparation::Receipt(result) => return Ok(task_outcome(result)),
        TaskPreparation::Query(query) => {
            let summaries = log.store().subagents();
            let result = match query.mode {
                TaskMode::List => task::list_receipt(&summaries, &[], 0),
                TaskMode::Wait => crate::task::wait_receipt(&query, &summaries, ""),
                TaskMode::Interrupt => crate::task::interrupt_receipt(&query),
                TaskMode::Stop => {
                    let receipt = crate::task::stop_receipt(&query, &summaries);
                    if let Some(agent_id) = receipt.tombstone.as_deref() {
                        write_stop_tombstone(host, log, agent_id, &summaries);
                    }
                    receipt.result
                }
                other => unsupported_task_mode_receipt(other),
            };
            return Ok(task_outcome(result));
        }
    };

    // `task mode="resume"`：`startSubagentResume` 的守卫/恢复/续聊与前台派发共用结算。
    if dispatch.mode == TaskMode::Resume {
        let started = match begin_subagent_resume(host, log, plan, config, dispatch) {
            Ok(started) => started,
            Err(message) => {
                task::restore_start_failure(state);
                return Ok(task_outcome(task::resume_failed_receipt(&message)));
            }
        };
        let ResumeStart {
            dispatch,
            mut child_store,
            role,
            messages,
            child_dir,
        } = started;
        let started_at_ms = host.now_ms();
        let agent_type = dispatch
            .agent_type
            .clone()
            .unwrap_or_else(|| "general".to_owned());
        let result = run_child_agent(
            host,
            log,
            runner,
            plan,
            state,
            config,
            ChildRun {
                dispatch: &dispatch,
                child_store: &mut child_store,
                messages,
                role: &role,
                child_dir: &child_dir,
                call_id: &call.id,
                agent_type: &agent_type,
                started_at_ms,
            },
        )
        .await;
        let _ = child_store.close();
        return match result {
            Ok(result) => Ok(task_outcome(task::finish_receipt(result, state))),
            Err(error) => Err(error),
        };
    }

    let agent_type = dispatch
        .agent_type
        .as_deref()
        .unwrap_or("general")
        .to_owned();
    let Some(mut role) = host.subagent_role_config(&agent_type) else {
        task::restore_start_failure(state);
        return Ok(task_outcome(task::start_failed_receipt(&format!(
            "agent_type \"{agent_type}\" is not wired in this runtime."
        ))));
    };
    if let Some(provider_id) = dispatch
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if let Some(provider) = host.resolve_subagent_provider(provider_id) {
            role.provider = provider;
        }
    }
    apply_reasoning_effort(&mut role.provider, dispatch.reasoning_effort.as_deref());

    // Node 的 beginSubagent：先生成 agentId / startedAt / startedAtMs，再建子会话。
    dispatch.agent_id = host.next_uuid();
    dispatch.started_at = host.now_iso();
    let started_at_ms = host.now_ms();

    let child_dir = Path::new(&config.sessions_dir)
        .join("subagents")
        .join(&plan.session_id);
    let child_path = child_dir.join(format!("{}.jsonl", dispatch.agent_id));
    let workspace = plan.workspace.as_deref().unwrap_or_default();
    let options = CreateOptions {
        id: Some(dispatch.agent_id.clone()),
        parent_session_id: Some(plan.session_id.clone()),
        root_session_id: Some(plan.session_id.clone()),
        agent_kind: Some("subagent".to_owned()),
        agent_type: dispatch.agent_type.clone(),
        parent_call_id: Some(call.id.clone()),
        description: Some(dispatch.description.clone()),
        trace_id: Some(config.trace_id.clone()),
        // Node 建子会话时 `mode === "fork"` 才写 forkedFrom（无论历史是否超限）。
        forked_from: (dispatch.mode == TaskMode::Fork).then(|| plan.session_id.clone()),
        ..CreateOptions::default()
    };

    state.starting += 1;
    let mut child_store = match host.create_subagent_store(&child_path, workspace, &options) {
        Ok(store) => store,
        Err(error) => {
            state.starting = state.starting.saturating_sub(1);
            task::restore_start_failure(state);
            return Ok(task_outcome(task::start_failed_receipt(&error)));
        }
    };

    // Node 的 fork 分支：父历史是 `session.effectiveMessages`（不含 system 消息）；历史超过
    // 当前模型窗口 60% 时退回 spawn（不复制父历史，子 Agent 用自己的角色提示词）。
    let fork_history: Option<Vec<Value>> = if dispatch.mode == TaskMode::Fork {
        let history: Vec<Value> = plan
            .messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) != Some("system"))
            .cloned()
            .collect();
        let window = plan
            .provider
            .get("contextWindow")
            .and_then(Value::as_f64)
            .filter(|window| window.is_finite())
            .unwrap_or(128_000.0);
        (estimate_messages_tokens(&history) <= window * 0.6).then_some(history)
    } else {
        None
    };

    // `switchSession` 后 `setApprovalMode` 落 session_settings，再落标题：键序 = Node 的 append。
    let prepared = (|| -> Result<(), meow_session::SessionError> {
        if let Some(history) = &fork_history {
            for message in history {
                let Ok(text) = serde_json::to_string(message) else {
                    continue;
                };
                let Ok(value) = JsValue::parse(&text) else {
                    continue;
                };
                child_store.append_message(&value)?;
            }
            child_store.append_context_note(FORK_CONTRACT_NOTE, "subagent")?;
        }
        let mut settings = JsObject::new();
        settings.set("approvalMode", JsValue::from(role.approval_mode.as_str()));
        settings.set(
            "providerId",
            JsValue::from(provider_field(&role.provider, "id")),
        );
        settings.set(
            "model",
            JsValue::from(provider_field(&role.provider, "model")),
        );
        child_store.append_session_settings(&JsValue::Object(settings))?;
        child_store.append_title(dispatch.description.clone())?;
        child_store.flush()
    })();
    if let Err(error) = prepared {
        state.starting = state.starting.saturating_sub(1);
        let _ = child_store.close();
        task::restore_start_failure(state);
        return Ok(task_outcome(task::start_failed_receipt(&error.to_string())));
    }

    state.starting = state.starting.saturating_sub(1);

    let mut running = JsObject::new();
    running.set("agentId", JsValue::from(dispatch.agent_id.as_str()));
    running.set("callId", JsValue::from(call.id.as_str()));
    running.set("description", JsValue::from(dispatch.description.as_str()));
    if let Some(agent_type) = dispatch.agent_type.as_deref() {
        running.set("agentType", JsValue::from(agent_type));
    }
    running.set("background", JsValue::from(dispatch.background));
    running.set("status", JsValue::from("running"));
    running.set("startedAt", JsValue::from(dispatch.started_at.as_str()));
    if let Err(error) = log
        .store_mut()
        .append_subagent(&JsValue::Object(running))
        .and_then(|_| log.flush())
    {
        let _ = child_store.close();
        task::restore_start_failure(state);
        return Err(error.to_string());
    }

    host.emit(task::subagent_started_event(
        &plan.session_id,
        &plan.session_id,
        &call.id,
        &dispatch,
    ));
    if host.hooks_enabled() {
        let mut event = json!({
            "hook": "subagent_start",
            "sessionId": plan.session_id,
            "agentId": dispatch.agent_id,
        });
        if let Some(object) = event.as_object_mut() {
            if let Some(agent_type) = dispatch.agent_type.as_deref() {
                object.insert("agentType".to_owned(), Value::from(agent_type));
            }
            object.insert(
                "description".to_owned(),
                Value::from(dispatch.description.as_str()),
            );
            object.insert("background".to_owned(), Value::Bool(dispatch.background));
            if !dispatch.prompt.is_empty() {
                object.insert(
                    "prompt".to_owned(),
                    Value::from(clip_text(&dispatch.prompt, 2_000)),
                );
            }
        }
        let _ = host.run_hook("subagent_start", event);
    }

    let initial_messages = if let Some(history) = &fork_history {
        // fork 继承父 system（父 system 已经在 `plan.messages` 里）+ 父历史 + 尾部契约注记。
        let mut messages: Vec<Value> = plan
            .messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
            .cloned()
            .collect();
        messages.extend(history.iter().cloned());
        messages.push(json!({ "role": "user", "content": FORK_CONTRACT_NOTE }));
        messages
    } else {
        vec![json!({
            "role": "system",
            "content": role.system_prompt,
        })]
    };

    let child_config = TaskConfig {
        profile_name: config.profile_name.clone(),
        max_foreground: config.max_foreground,
        budget: state.budget.saturating_sub(1),
        max_depth: config.max_depth,
        depth: config.depth + 1,
        sessions_dir: child_dir.to_string_lossy().into_owned(),
        trace_id: config.trace_id.clone(),
        allowed_roles: config.allowed_roles.clone(),
        plan_steps: Vec::new(),
    };

    if dispatch.background {
        // 后台：子会话与 running 条目已经落盘，把子回合交给宿主线程跑，父回合立即回执。
        // 中止/插话登记在这里建；后台线程启动后会取走同一份 token / 通道。
        let _ = host.child_cancel(&dispatch.agent_id);
        let request = BackgroundSubagentRequest {
            parent_session_id: plan.session_id.clone(),
            agent_id: dispatch.agent_id.clone(),
            call_id: call.id.clone(),
            description: dispatch.description.clone(),
            agent_type: agent_type.clone(),
            prompt: dispatch.prompt.clone(),
            started_at: dispatch.started_at.clone(),
            started_at_ms,
            initial_messages: initial_messages.clone(),
            background: true,
            role: role.clone(),
            child_path: child_path.clone(),
            workspace: plan.workspace.clone(),
            task_config: child_config,
            trace_id: config.trace_id.clone(),
        };
        let _ = child_store.close();
        if !host.spawn_background_subagent(request) {
            task::restore_start_failure(state);
            return Ok(task_outcome(task::start_failed_receipt(
                "background subagent runtime is unavailable",
            )));
        }
        state.live_background = state.live_background.saturating_add(1);
        return Ok(task_outcome(task::background_receipt(&dispatch, state)));
    }

    if parallel {
        // 同一批多个前台 task：启动线程后立即返回，父回合等全部完成再回填结果。
        let _ = host.child_cancel(&dispatch.agent_id);
        let request = BackgroundSubagentRequest {
            parent_session_id: plan.session_id.clone(),
            agent_id: dispatch.agent_id.clone(),
            call_id: call.id.clone(),
            description: dispatch.description.clone(),
            agent_type: agent_type.clone(),
            prompt: dispatch.prompt.clone(),
            started_at: dispatch.started_at.clone(),
            started_at_ms,
            initial_messages: initial_messages.clone(),
            background: false,
            role: role.clone(),
            child_path: child_path.clone(),
            workspace: plan.workspace.clone(),
            task_config: child_config,
            trace_id: config.trace_id.clone(),
        };
        let _ = child_store.close();
        let Some(receiver) = host.spawn_foreground_subagent(request) else {
            task::restore_start_failure(state);
            return Ok(task_outcome(task::start_failed_receipt(
                "parallel subagent runtime is unavailable",
            )));
        };
        state.live_foreground = state.live_foreground.saturating_add(1);
        *started = Some(StartedTask {
            call: call.clone(),
            agent_id: dispatch.agent_id.clone(),
            started_at_ms,
            receiver,
            hook_started_at: None,
        });
        return Ok(task_outcome(task::background_receipt(&dispatch, state)));
    }

    let messages = initial_messages;
    let result = run_child_agent(
        host,
        log,
        runner,
        plan,
        state,
        config,
        ChildRun {
            dispatch: &dispatch,
            child_store: &mut child_store,
            messages,
            role: &role,
            child_dir: &child_dir,
            call_id: &call.id,
            agent_type: &agent_type,
            started_at_ms,
        },
    )
    .await;
    let _ = child_store.close();
    match result {
        Ok(result) => Ok(task_outcome(task::finish_receipt(result, state))),
        Err(error) => Err(error),
    }
}

/// `completedSubagentResult` + extraParts：报告、宿主校验块、门禁消息、续聊提示。
pub fn completed_receipt_with_extras(
    report: &str,
    agent_id: &str,
    extras: &[String],
) -> TaskResult {
    let report = report.trim();
    let report = if report.encode_utf16().count() > 4_000 {
        format!("{}…", meow_workflow::text_js::truncate_utf16(report, 4_000))
    } else {
        report.to_owned()
    };
    let mut parts = Vec::new();
    if report.is_empty() {
        parts.push("Subagent finished without a final report.".to_owned());
    } else {
        parts.push(format!(
            "Subagent report:
{report}"
        ));
    }
    parts.extend(extras.iter().cloned());
    parts.push(format!(
        "[agent id: {agent_id}] Use this id with task mode \"resume\" to continue this subagent later."
    ));
    TaskResult {
        output: parts.join(
            "

",
        ),
        ok: true,
        status: SubagentStatus::Completed,
        error: None,
        usage: None,
    }
}

/// 工具结果的附件按 `meow-events` 的类型发出去：反序列化失败的单条丢掉（`ToolOutcome` 里
/// 装的是 `serde_json::Value`，形状由各工具自己保证）。
fn tool_images(outcome: &crate::tools::ToolOutcome) -> Vec<meow_events::ToolImage> {
    outcome
        .images
        .iter()
        .filter_map(|value| serde_json::from_value(value.clone()).ok())
        .collect()
}

fn tool_videos(outcome: &crate::tools::ToolOutcome) -> Vec<meow_events::ToolVideoRef> {
    outcome
        .videos
        .iter()
        .filter_map(|value| serde_json::from_value(value.clone()).ok())
        .collect()
}

/// 插件 payload 的 input 统一成对象：非对象一律给空对象（↔ `hookInput`）。
fn hook_input(input: &Value) -> Value {
    if input.is_object() {
        input.clone()
    } else {
        json!({})
    }
}

/// 给子 Agent 的 hook 事件补作用域字段（↔ Node `hookScopeFields`）。
fn with_child_hook_scope(
    mut event: Value,
    parent_session_id: &str,
    agent_id: &str,
    agent_type: Option<&str>,
) -> Value {
    if let Some(object) = event.as_object_mut() {
        if !object.contains_key("rootSessionId") {
            object.insert("rootSessionId".to_owned(), Value::from(parent_session_id));
        }
        if !object.contains_key("agentId") {
            object.insert("agentId".to_owned(), Value::from(agent_id));
        }
        if let Some(agent_type) = agent_type
            && !object.contains_key("agentType")
        {
            object.insert("agentType".to_owned(), Value::from(agent_type));
        }
        if !object.contains_key("parentSessionId") {
            object.insert("parentSessionId".to_owned(), Value::from(parent_session_id));
        }
    }
    event
}

/// `clipText(text, max)`：trim 后按 UTF-16 码元截断并追加省略号。
fn clip_text(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() > max {
        format!("{}…", meow_workflow::text_js::truncate_utf16(trimmed, max))
    } else {
        trimmed.to_owned()
    }
}

/// `approval_required` 事件；`hookReason` 只在 PreToolUse/`permission_request` 触发的
/// 审批里带上（Node `registerApproval` 的 `hookReason` 字段）。
fn approval_required_with_hook_reason(
    request: &crate::approval::ApprovalRequest,
    diff: Option<&str>,
    risk: Option<&meow_approval::CommandRisk>,
    hook_reason: Option<&str>,
) -> MeowEvent {
    let mut event = crate::approval::approval_required_event_with_risk(request, diff, risk);
    if let meow_events::EventPayload::ApprovalRequired(payload) = &mut event.payload {
        if request.stale {
            payload.stale = Some(true);
        }
        if let Some(reason) = hook_reason {
            payload.hook_reason = Some(reason.to_owned());
        }
    }
    event
}

/// `validateToolInput(tool, rewritten)`：tool_call hook 改写后的参数重校验。
///
/// 只有 core 侧有对应校验器的工具才检（`task` / `update_plan`）；其余工具由执行器
/// 自行拒绝非法入参。
fn revalidate_tool_input(tool: &str, input: &Value) -> Result<(), String> {
    match tool {
        "task" => task::validate_task_input(&input.to_string())
            .map(|_| ())
            .map_err(|error| error.reason()),
        "update_plan" => validate_plan_input(input).map(|_| ()),
        _ => Ok(()),
    }
}

/// 插件 hook：`tool_call`（block / ask / 改写执行参数）。
///
/// 返回 `Ok(Some(reason))` = hook 要求人工确认；`Ok(None)` = 继续；`Err(outcome)` = 直接
/// 作为工具结果返回（block 或改写后的参数非法）。`call` / `input` 在合法改写时就地更新，
/// 后续审批与执行都使用改写后的入参（与 Node 的调用顺序一致）。
fn run_tool_call_hook(
    host: &dyn TurnHost,
    session_id: &str,
    call: &mut ToolCallInput,
    input: &mut Value,
) -> Result<Option<String>, Box<crate::tools::ToolOutcome>> {
    if !host.has_hooks("tool_call") {
        return Ok(None);
    }
    let Some(hook) = host.run_hook(
        "tool_call",
        json!({
            "hook": "tool_call",
            "sessionId": session_id,
            "callId": call.id,
            "tool": call.name,
            "input": &*input,
        }),
    ) else {
        return Ok(None);
    };
    if hook.get("block").and_then(Value::as_bool) == Some(true) {
        let output = match hook.get("reason").and_then(Value::as_str) {
            Some(reason) if !reason.is_empty() => {
                format!("Tool call blocked by plugin: {reason}")
            }
            _ => "Tool call blocked by plugin.".to_owned(),
        };
        return Err(Box::new(crate::tools::ToolOutcome::text(output, false)));
    }
    let ask_reason = (hook.get("permission").and_then(Value::as_str) == Some("ask")).then(|| {
        hook.get("reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
            .unwrap_or("The PreToolUse hook requests approval.")
            .to_owned()
    });
    if let Some(updated) = hook.get("input").filter(|value| value.is_object()) {
        if let Err(error) = revalidate_tool_input(&call.name, updated) {
            let raw = updated.to_string();
            let reason =
                format!("a tool_call hook rewrote the arguments into something invalid ({error})");
            let output = meow_tool_misc::misc::format_tool_rejection(
                &call.name,
                meow_tool_misc::misc::RejectionKind::InvalidArguments,
                &reason,
                Some(&raw),
                None,
                None,
            );
            return Err(Box::new(crate::tools::ToolOutcome::text(output, false)));
        }
        call.arguments = updated.to_string();
        *input = updated.clone();
    }
    Ok(ask_reason)
}

/// 插件 hook：`permission_request`（审批弹窗与 hook 并行时的自动应答）。
fn run_permission_request_hook(
    host: &dyn TurnHost,
    session_id: &str,
    call: &ToolCallInput,
    input: &Value,
) -> Option<Value> {
    if !host.has_hooks("permission_request") {
        return None;
    }
    host.run_hook(
        "permission_request",
        json!({
            "hook": "permission_request",
            "sessionId": session_id,
            "callId": call.id,
            "tool": call.name,
            "input": input,
        }),
    )
}

/// 插件 hook：`tool_result`（可改写 `output` / `ok`）。
fn apply_tool_result_hook(
    host: &dyn TurnHost,
    session_id: &str,
    call: &ToolCallInput,
    input: &Value,
    outcome: &mut crate::tools::ToolOutcome,
) {
    // Node 的 ask_user / context_status / admit 分支在 applyToolResultHook 之前就 return。
    if matches!(call.name.as_str(), "context_status" | "ask_user" | "admit")
        || !host.has_hooks("tool_result")
    {
        return;
    }
    let hook_input_value = if input.is_object() {
        input.clone()
    } else {
        json!({})
    };
    let Some(hook) = host.run_hook(
        "tool_result",
        json!({
            "hook": "tool_result",
            "sessionId": session_id,
            "callId": call.id,
            "tool": call.name,
            "input": hook_input_value,
            "output": outcome.output.clone(),
            "ok": outcome.ok,
        }),
    ) else {
        return;
    };
    if let Some(output) = hook.get("output").and_then(Value::as_str) {
        outcome.output = output.to_owned();
    }
    if let Some(ok) = hook.get("ok").and_then(Value::as_bool) {
        outcome.ok = ok;
    }
}

/// PreToolUse hook `permission:"ask"` 的统一落地（↔ Node `approveHookAsk`）。
///
/// 返回 `Ok(None)` = 批准可继续；`Ok(Some(outcome))` = 拒绝结果；`Err` = 落盘失败。
fn approve_hook_ask(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    plan: &TurnPlan,
    call: &ToolCallInput,
    input: &Value,
    hook_reason: &str,
) -> Result<Option<crate::tools::ToolOutcome>, String> {
    let request = crate::approval::ApprovalRequest {
        call_id: call.id.clone(),
        session_id: plan.session_id.clone(),
        workspace: plan.workspace.clone(),
        tool: call.name.clone(),
        input: input.clone(),
        diff: None,
        risk: None,
        stale: false,
        hook_reason: Some(hook_reason.to_owned()),
        sandbox_escape: None,
        parent_session_id: None,
        agent_id: None,
        agent_description: None,
    };
    log.approval_requested(
        &plan.turn_id,
        &call.id,
        &call.name,
        &to_js(input),
        None,
        None,
    )
    .map_err(|error| error.to_string())?;
    log.flush().map_err(|error| error.to_string())?;
    host.emit(approval_required_with_hook_reason(
        &request,
        None,
        None,
        Some(hook_reason),
    ));
    let mut decision = crate::approval::ApprovalDecision::Approved;
    let mut by_hook = false;
    let mut hook_denied_label: Option<String> = None;
    if let Some(hook) = run_permission_request_hook(host, &plan.session_id, call, input) {
        match hook.get("permission").and_then(Value::as_str) {
            Some("allow") => {
                decision = crate::approval::ApprovalDecision::Approved;
                by_hook = true;
            }
            Some("deny") => {
                let reason = hook
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty());
                hook_denied_label = Some(reason.unwrap_or("PermissionRequest hook").to_owned());
                decision = crate::approval::ApprovalDecision::Denied { feedback: None };
                by_hook = true;
            }
            _ => {}
        }
    }
    if !by_hook {
        decision = host.approve(&request);
    }
    let aborted_wait = !decision.is_approved() && !by_hook && host.aborted();
    host.emit(crate::approval::approval_resolved_event_by(
        &plan.session_id,
        &call.id,
        &decision,
        if by_hook {
            meow_events::ApprovalBy::Hook
        } else if aborted_wait {
            meow_events::ApprovalBy::Abort
        } else {
            meow_events::ApprovalBy::User
        },
    ));
    log.approval(
        &call.id,
        &call.name,
        &to_js(input),
        decision.is_approved(),
        &plan.turn_id,
        if by_hook {
            Some("permission_request_hook")
        } else if aborted_wait {
            Some("aborted")
        } else {
            None
        },
    )
    .map_err(|error| error.to_string())?;
    if decision.is_approved() {
        Ok(None)
    } else {
        let output = match hook_denied_label {
            Some(label) => format!(
                "Permission denied by hook: {label}.{}",
                crate::approval::DENIAL_GUIDANCE
            ),
            None => crate::approval::denial_output(&decision),
        };
        Ok(Some(crate::tools::ToolOutcome::text(output, false)))
    }
}

/// 发 `tool_execution_start` 并记下起点与 input（没有 hook 宿主时零开销）。
fn emit_tool_execution_start(
    host: &mut dyn TurnHost,
    session_id: &str,
    call: &ToolCallInput,
    input: &Value,
    parallel: bool,
) -> Option<(f64, Value)> {
    if !host.hooks_enabled() {
        return None;
    }
    let started_at = host.now_ms();
    let hook_input_value = hook_input(input);
    let event = if parallel {
        json!({
            "hook": "tool_execution_start",
            "sessionId": session_id,
            "callId": call.id,
            "tool": call.name,
            "input": hook_input_value,
            "parallel": true,
            "startedAt": started_at,
        })
    } else {
        json!({
            "hook": "tool_execution_start",
            "sessionId": session_id,
            "callId": call.id,
            "tool": call.name,
            "input": hook_input_value,
            "startedAt": started_at,
        })
    };
    let _ = host.run_hook("tool_execution_start", event);
    Some((started_at, hook_input_value))
}

/// 发 `tool_execution_end`：起点来自 [`emit_tool_execution_start`]。
fn emit_tool_execution_end(
    host: &mut dyn TurnHost,
    session_id: &str,
    call_id: &str,
    tool: &str,
    started: Option<&(f64, Value)>,
    output: &str,
    ok: bool,
) {
    if !host.hooks_enabled() {
        return;
    }
    let Some((started_at, input)) = started else {
        return;
    };
    let duration_ms = (host.now_ms() - *started_at).max(0.0);
    let _ = host.run_hook(
        "tool_execution_end",
        json!({
            "hook": "tool_execution_end",
            "sessionId": session_id,
            "callId": call_id,
            "tool": tool,
            "input": input,
            "output": output,
            "ok": ok,
            "durationMs": duration_ms,
        }),
    );
}

/// 压缩质量观测：读取成功后登记「压缩后又读了压缩前碰过的文件」（Node `noteReread`）。
fn note_compaction_reads(
    host: &mut dyn TurnHost,
    plan: &TurnPlan,
    call: &ToolCallInput,
    input: &Value,
    outcome: &crate::tools::ToolOutcome,
) {
    if !outcome.ok || !outcome.images.is_empty() {
        return;
    }
    let Some(cwd) = plan.workspace.as_deref() else {
        return;
    };
    match call.name.as_str() {
        "read_file" => {
            if let Some(path) = input.get("path").and_then(Value::as_str) {
                host.note_compaction_reread(cwd, path);
            }
        }
        "read_many" => {
            if let Some(items) = input.get("paths").and_then(Value::as_array) {
                for item in items {
                    let path = item
                        .as_str()
                        .or_else(|| item.get("path").and_then(Value::as_str));
                    if let Some(path) = path {
                        host.note_compaction_reread(cwd, path);
                    }
                }
            }
        }
        _ => {}
    }
}

/// 回合末推进压缩质量观测窗口；归零时落 `compaction_quality` 条目并广播。
fn tick_compaction_quality(host: &mut dyn TurnHost, log: &mut SessionLog<'_>, plan: &TurnPlan) {
    let Some(report) = host.tick_compaction_quality() else {
        return;
    };
    let mut input = JsObject::new();
    input.set("compactionId", JsValue::from(report.compaction_id.clone()));
    input.set("baselineCount", JsValue::from(report.baseline_count));
    input.set(
        "rereadPaths",
        JsValue::Array(
            report
                .reread_paths
                .iter()
                .map(|path| JsValue::from(path.as_str()))
                .collect(),
        ),
    );
    input.set("windowTurns", JsValue::from(report.window_turns as f64));
    if log
        .store_mut()
        .append_compaction_quality(&JsValue::Object(input))
        .is_err()
    {
        return;
    }
    let _ = log.flush();
    host.emit(MeowEvent::new(
        meow_events::EventPayload::CompactionQuality(meow_events::CompactionQuality {
            session_id: plan.session_id.clone(),
            compaction_id: report.compaction_id,
            baseline_count: meow_events::JsNumber::from(report.baseline_count),
            reread_paths: report.reread_paths,
            window_turns: meow_events::JsNumber::from(report.window_turns as f64),
        }),
    ));
}

/// 发一条带附件的 `tool_output`：没有附件时走原来的构造器（帧逐字节不变）。
fn emit_tool_output(
    host: &mut dyn TurnHost,
    session_id: &str,
    call_id: &str,
    outcome: &crate::tools::ToolOutcome,
) {
    let images = tool_images(outcome);
    let videos = tool_videos(outcome);
    if images.is_empty() && videos.is_empty() {
        host.emit(events::tool_output(
            session_id,
            call_id,
            &outcome.output,
            false,
        ));
        return;
    }
    host.emit(events::tool_output_with(
        session_id,
        call_id,
        &outcome.output,
        false,
        images,
        videos,
    ));
}

/// 本轮用户消息（`runtime.ts` 的 `ChatMessage`）：附件按 Node 的顺序追加在 `content` 之后，
/// 空数组不写键（`images?.length ? { images } : {}`）。
pub fn user_message(plan: &TurnPlan) -> Value {
    let mut message = serde_json::Map::new();
    message.insert("role".to_owned(), Value::from("user"));
    message.insert("content".to_owned(), Value::from(plan.text.clone()));
    if !plan.images.is_empty() {
        message.insert("images".to_owned(), Value::Array(plan.images.clone()));
    }
    if !plan.documents.is_empty() {
        message.insert("documents".to_owned(), Value::Array(plan.documents.clone()));
    }
    Value::Object(message)
}

fn task_outcome(result: TaskResult) -> crate::tools::ToolOutcome {
    crate::tools::ToolOutcome::text(result.output, result.ok)
}

fn provider_field<'a>(provider: &'a Value, key: &str) -> &'a str {
    provider
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// `selectSubagentProviders` 的 `reasoning_effort` 校验：服务商声明了非空 `reasoningLevels`
/// 时必须包含该档位才写入，否则忽略（避免把非法档位发给服务商导致整轮失败）。
fn apply_reasoning_effort(provider: &mut Value, effort: Option<&str>) {
    let Some(effort) = effort.map(str::trim).filter(|effort| !effort.is_empty()) else {
        return;
    };
    let allowed = match provider.get("reasoningLevels").and_then(Value::as_array) {
        Some(levels) if !levels.is_empty() => {
            levels.iter().any(|level| level.as_str() == Some(effort))
        }
        _ => true,
    };
    if !allowed {
        return;
    }
    if let Value::Object(properties) = provider {
        properties.insert(
            "reasoningEffort".to_owned(),
            Value::String(effort.to_owned()),
        );
    }
}

fn subagent_status_str(status: SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Running => "running",
        SubagentStatus::Completed => "completed",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Aborted => "aborted",
        SubagentStatus::Interrupted => "interrupted",
    }
}

/// `list` / `wait` / `interrupt` / `stop` 的回执入口（`TaskPreparation::Query` 之外的直通路径）。
///
/// `wait` 的终态要读子会话转录（`finalAssistantReport`）：转录缺失 / 头部不属于本父会话时
/// 走 Node 的「Saved subagent transcript could not be read」分支，索引里的终态保持不变。
fn task_query_receipt(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    config: &TaskConfig,
    plan: &TurnPlan,
    mode: TaskMode,
    agent_id: Option<&str>,
) -> TaskResult {
    let summaries = log.store().subagents();
    let query = crate::task::TaskQuery {
        mode,
        agent_id: agent_id.map(str::to_owned),
        timeout_ms: None,
    };
    match mode {
        TaskMode::List => crate::task::list_receipt(&summaries, &[], 0),
        TaskMode::Wait => wait_receipt_with_transcript(host, log, config, plan, &query, &summaries),
        TaskMode::Interrupt => {
            if let Some(agent_id) = query.agent_id.as_deref() {
                host.cancel_child_agent(agent_id);
            }
            crate::task::interrupt_receipt(&query)
        }
        TaskMode::Stop => {
            if let Some(agent_id) = query.agent_id.as_deref() {
                host.cancel_child_agent(agent_id);
            }
            let receipt = crate::task::stop_receipt(&query, &summaries);
            if let Some(agent_id) = receipt.tombstone.as_deref() {
                write_stop_tombstone(host, log, agent_id, &summaries);
            }
            receipt.result
        }
        other => unsupported_task_mode_receipt(other),
    }
}

/// `stopSubagent` 的墓碑（`runtime.ts:7180` 附近）：`status = aborted`、`error = "stopped by
/// task tool"`、`stoppedAt = endedAt = 现在`。漏写的话下次 resume / fork 还能把它拉起来。
fn write_stop_tombstone(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    agent_id: &str,
    summaries: &[meow_session::SubagentSummary],
) {
    let Some(summary) = summaries.iter().find(|item| item.agent_id == agent_id) else {
        return;
    };
    let now = host.now_iso();
    let mut object = JsObject::new();
    object.set("agentId", JsValue::from(summary.agent_id.as_str()));
    object.set("callId", JsValue::from(summary.call_id.as_str()));
    object.set("description", JsValue::from(summary.description.as_str()));
    if let Some(agent_type) = summary.agent_type.as_deref() {
        object.set("agentType", JsValue::from(agent_type));
    }
    object.set("status", JsValue::from("aborted"));
    object.set("startedAt", JsValue::from(summary.started_at.as_str()));
    object.set("endedAt", JsValue::from(now.as_str()));
    object.set("error", JsValue::from("stopped by task tool"));
    object.set("stoppedAt", JsValue::from(now.as_str()));
    let _ = log.store_mut().append_subagent(&JsValue::Object(object));
    let _ = log.flush();
}

/// `readSubagentWaitResult`：活跃表里没有该 id 时的终态回执。
///
/// - 形状 / 归属 / 后台判定与 Node 同序（`running` 但不在活跃表 → `interrupted`）；
/// - 终态读 `<sessions_dir>/subagents/<父会话>/<agentId>.jsonl` 的 `finalAssistantReport`；
/// - `usage` 来自父会话 `subagent` 索引里最后一条同 id 条目的 `usage`（Node 的
///   `summary.usage`；Rust 的 [`meow_session::SubagentSummary`] 不带这个字段，单独解析）。
fn wait_receipt_with_transcript(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    config: &TaskConfig,
    plan: &TurnPlan,
    query: &crate::task::TaskQuery,
    summaries: &[meow_session::SubagentSummary],
) -> TaskResult {
    let agent_id = query
        .agent_id
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if !crate::task::is_valid_agent_id(&agent_id) {
        return crate::task::wait_receipt(query, summaries, "");
    }
    let Some(summary) = summaries
        .iter()
        .find(|summary| summary.agent_id == agent_id)
        .cloned()
    else {
        return crate::task::wait_receipt(query, summaries, "");
    };
    if summary.background && summary.status == "running" {
        // 活跃后台子 Agent：宿主等它完成（长轮询），超时回「仍在运行」。
        let timeout = query
            .timeout_ms
            .unwrap_or(crate::task::SUBAGENT_WAIT_DEFAULT_MS);
        if let Some(completion) = host.wait_background_completion(&summary, timeout) {
            let mut done = summary.clone();
            done.status = subagent_status_str(completion.status).to_owned();
            done.error = completion.error.clone();
            return crate::task::wait_terminal_receipt(
                &done,
                &agent_id,
                &completion.report,
                completion.usage.clone(),
            );
        }
        return crate::task::still_running_receipt(&agent_id, timeout);
    }
    if !summary.background || summary.status == "running" {
        return crate::task::wait_receipt(query, summaries, "");
    }

    let usage = crate::task::summary_usage(log.store().entries(), &agent_id);
    let path = Path::new(&config.sessions_dir)
        .join("subagents")
        .join(&plan.session_id)
        .join(format!("{agent_id}.jsonl"));
    let unavailable = || {
        crate::task::wait_unreadable_receipt(
            &summary,
            &agent_id,
            crate::task::ResumeError::NotFound.message(),
            usage.clone(),
        )
    };
    let Ok(mut store) = host.load_subagent_store(&path) else {
        return unavailable();
    };
    if crate::task::resume_header(store.entries(), &plan.session_id).is_err() {
        let _ = store.close();
        return unavailable();
    }
    let (report, _child_usage) = child_report_and_usage(&store);
    let _ = store.close();
    crate::task::wait_terminal_receipt(&summary, &agent_id, &report, usage)
}

/// `validatePlanInput`（`runtime.ts:10293`）：最多 12 步、标题非空、状态四选一。
///
/// 错误文案逐字对齐（工具结果里会原样回给模型）。
fn validate_plan_input(
    input: &Value,
) -> Result<(Vec<meow_events::PlanStep>, Option<String>), String> {
    let args = input.as_object();
    let raw_steps = args
        .and_then(|map| map.get("steps"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if raw_steps.is_empty() {
        return Err("steps must be a non-empty array.".to_owned());
    }
    if raw_steps.len() > 12 {
        return Err("A plan can contain at most 12 steps.".to_owned());
    }
    let mut steps = Vec::with_capacity(raw_steps.len());
    for raw in &raw_steps {
        let step = raw.as_object();
        let title = step
            .and_then(|map| map.get("title"))
            .and_then(Value::as_str)
            .map(meow_store::js::trim_js)
            .unwrap_or_default();
        if title.is_empty() {
            return Err("Every plan step must have a non-empty title.".to_owned());
        }
        let status = step
            .and_then(|map| map.get("status"))
            .map(js_status_text)
            .unwrap_or_default();
        let status = match status.as_str() {
            "pending" => meow_events::PlanStepStatus::Pending,
            "in_progress" => meow_events::PlanStepStatus::InProgress,
            "completed" => meow_events::PlanStepStatus::Completed,
            "cancelled" => meow_events::PlanStepStatus::Cancelled,
            _ => return Err(format!("Invalid plan step status: {status}")),
        };
        steps.push(meow_events::PlanStep {
            title: title.to_owned(),
            status,
        });
    }
    let explanation = args
        .and_then(|map| map.get("explanation"))
        .and_then(Value::as_str)
        .map(meow_store::js::trim_js)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    Ok((steps, explanation))
}

/// `String(status)`：非字符串按 JS 的强制转换写（`undefined` → `undefined`）。
fn js_status_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => {
            meow_context::js::number_to_string(number.as_f64().unwrap_or_default())
        }
        Value::Array(_) | Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `renderPlan`（`runtime.ts:272`）：`1. [status] title` 逐行。
fn render_plan(steps: &[meow_events::PlanStep]) -> String {
    crate::plan_freshness::render_steps(steps)
}

fn plan_status_text(status: &meow_events::PlanStepStatus) -> &'static str {
    crate::plan_freshness::status_text(status)
}

/// 落盘用的 `steps` 数组（键序 `title` → `status`，与 Node 的对象字面量一致）。
fn plan_steps_value(steps: &[meow_events::PlanStep]) -> meow_session::json::JsValue {
    let mut list = Vec::with_capacity(steps.len());
    for step in steps {
        let mut object = meow_session::json::JsObject::new();
        object.set(
            "title",
            meow_session::json::JsValue::string(step.title.clone()),
        );
        object.set(
            "status",
            meow_session::json::JsValue::string(plan_status_text(&step.status)),
        );
        list.push(meow_session::json::JsValue::Object(object));
    }
    meow_session::json::JsValue::Array(list)
}

/// `normalizeAskQuestions` + Node 的兜底（一题都没有时给一句「请补充说明你的需求」）。
///
/// 输出是 [`meow_events::AskUserQuestion`]：`options` 纯文本、`descriptions` 与之一一对应
/// （没有描述就整段缺席）。
fn ask_questions(input: &Value) -> Vec<meow_events::AskUserQuestion> {
    let normalized = meow_tools::ask::normalize_ask_questions(input);
    if normalized.is_empty() {
        // 兜底：模型偶尔漏了 `question` 字样但把选项放在顶层/第一题里——
        // 选项能救就救，别让用户面对一张没有可点项的卡片。
        let raw_options = input
            .get("options")
            .or_else(|| input.pointer("/questions/0/options"))
            .and_then(Value::as_array);
        let mut options = Vec::new();
        let mut descriptions = Vec::new();
        for option in raw_options.into_iter().flatten().take(4) {
            let label = meow_tools::ask::ask_option_label(option, 120);
            if label.is_empty() {
                continue;
            }
            options.push(label);
            descriptions.push(meow_tools::ask::ask_option_description(option, 200));
        }
        return vec![meow_events::AskUserQuestion {
            question: "请补充说明你的需求".to_owned(),
            options,
            descriptions: descriptions
                .iter()
                .any(|text| !text.is_empty())
                .then_some(descriptions),
        }];
    }
    normalized
        .iter()
        .map(|item| {
            let question = item
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let options = item
                .get("options")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .map(|value| value.as_str().unwrap_or_default().to_owned())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let descriptions = item
                .get("descriptions")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .map(|value| value.as_str().unwrap_or_default().to_owned())
                        .collect::<Vec<_>>()
                });
            meow_events::AskUserQuestion {
                question,
                options,
                descriptions,
            }
        })
        .collect()
}

/// 工具结果正文（`runtime.ts:8883`）：`1. 问题` 一行，答案一行，缺答写「（未回答）」。
fn ask_output(questions: &[meow_events::AskUserQuestion], answers: &[String]) -> String {
    questions
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let answer = answers
                .get(index)
                .map(|text| meow_store::js::trim_js(text).to_owned())
                .unwrap_or_default();
            let answer = if answer.is_empty() {
                "（未回答）".to_owned()
            } else {
                answer
            };
            format!(
                "{}. {}
   → {answer}",
                index + 1,
                item.question
            )
        })
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

fn unsupported_task_mode_receipt(mode: TaskMode) -> TaskResult {
    let message = format!(
        "Task mode \"{}\" is not available in this runtime yet; only mode \"spawn\" is wired.",
        mode.as_str()
    );
    TaskResult {
        output: message.clone(),
        ok: false,
        status: SubagentStatus::Failed,
        error: Some(message),
        usage: None,
    }
}

/// `finalAssistantReport` + `usageTotals`：最后一条有正文的 assistant 消息，按 round 汇总 usage。
pub fn child_report_and_usage(store: &SessionStore) -> (String, Option<UsageSummary>) {
    let mut report = String::new();
    let mut rounds: Vec<(String, [f64; 4])> = Vec::new();
    for entry in store.entries() {
        let Some(text) = entry.stringify() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("message") => {
                let message = value.get("message");
                if message
                    .and_then(|item| item.get("role"))
                    .and_then(Value::as_str)
                    != Some("assistant")
                {
                    continue;
                }
                if let Some(content) = message
                    .and_then(|item| item.get("content"))
                    .and_then(Value::as_str)
                    .filter(|content| !content.trim().is_empty())
                {
                    report = content.to_owned();
                }
            }
            Some("usage") => {
                if value
                    .get("source")
                    .and_then(Value::as_str)
                    .is_some_and(|source| source != "chat")
                {
                    continue;
                }
                let totals = [
                    value
                        .get("inputTokens")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    value
                        .get("outputTokens")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    value
                        .get("cacheReadTokens")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    value
                        .get("cacheWriteTokens")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                ];
                let round = value
                    .get("roundId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match rounds.iter_mut().find(|(id, _)| *id == round) {
                    Some((_, existing)) => {
                        *existing = totals;
                    }
                    None => rounds.push((round, totals)),
                }
            }
            _ => {}
        }
    }
    if rounds.is_empty() {
        return (report, None);
    }
    let mut totals = [0.0f64; 4];
    for (_, round) in &rounds {
        for (slot, value) in round.iter().enumerate() {
            totals[slot] += value;
        }
    }
    (
        report,
        Some(UsageSummary {
            input_tokens: Some(meow_events::JsNumber::from(totals[0])),
            output_tokens: Some(meow_events::JsNumber::from(totals[1])),
            cache_read_tokens: Some(meow_events::JsNumber::from(totals[2])),
            cache_write_tokens: Some(meow_events::JsNumber::from(totals[3])),
        }),
    )
}

fn usage_value(usage: &UsageSummary) -> JsValue {
    let mut object = JsObject::new();
    if let Some(value) = usage.input_tokens {
        object.set("inputTokens", JsValue::from(value.value()));
    }
    if let Some(value) = usage.output_tokens {
        object.set("outputTokens", JsValue::from(value.value()));
    }
    if let Some(value) = usage.cache_read_tokens {
        object.set("cacheReadTokens", JsValue::from(value.value()));
    }
    if let Some(value) = usage.cache_write_tokens {
        object.set("cacheWriteTokens", JsValue::from(value.value()));
    }
    JsValue::Object(object)
}

/// 子 runtime 的事件出口：每条事件都带上 `{ agentId, parentSessionId, agentDescription }`
/// （对齐 Node `child.onEvent` 的转发），时钟 / id / 传输与父级共用。
pub struct SubagentHost<'a> {
    inner: &'a mut dyn TurnHost,
    meta: AgentEventMeta,
    agent_type: Option<String>,
    task_config: Option<TaskConfig>,
    /// 宿主观测：子 Agent 的文件改动与 run_command 起止对（门禁证据的唯一来源）。
    observations: std::rc::Rc<std::cell::RefCell<governance::ChildObservations>>,
    /// 单独中止这个子 Agent 的信号（父回合不受影响）。
    cancel: Option<meow_providers::net::CancelToken>,
    /// 用户插话通道（`POST /session/subagents/:id/steer` 的另一半）。
    steer: Option<std::sync::mpsc::Receiver<SubagentSteer>>,
}

impl<'a> SubagentHost<'a> {
    /// 后台子 Agent 用：把一个普通宿主包成「带 agentId/parentSessionId 事件元数据」的子宿主。
    pub fn for_child(
        inner: &'a mut dyn TurnHost,
        meta: AgentEventMeta,
        task_config: Option<TaskConfig>,
        cancel: Option<meow_providers::net::CancelToken>,
        steer: Option<std::sync::mpsc::Receiver<SubagentSteer>>,
    ) -> Self {
        Self {
            inner,
            meta,
            agent_type: None,
            task_config,
            observations: std::rc::Rc::new(std::cell::RefCell::new(
                governance::ChildObservations::default(),
            )),
            cancel,
            steer,
        }
    }

    /// 子 Agent 角色名：补进 hook 作用域字段（Node `hookScope.agentType`）。
    pub fn with_agent_type(mut self, agent_type: impl Into<String>) -> Self {
        self.agent_type = Some(agent_type.into());
        self
    }
}

impl TurnHost for SubagentHost<'_> {
    fn run_hook(&self, name: &str, mut event: Value) -> Option<Value> {
        if let Some(object) = event.as_object_mut() {
            if let Some(parent) = self.meta.parent_session_id.as_deref() {
                if !object.contains_key("rootSessionId") {
                    object.insert("rootSessionId".to_owned(), Value::from(parent));
                }
                if !object.contains_key("parentSessionId") {
                    object.insert("parentSessionId".to_owned(), Value::from(parent));
                }
            }
            if let Some(agent_id) = self.meta.agent_id.as_deref()
                && !object.contains_key("agentId")
            {
                object.insert("agentId".to_owned(), Value::from(agent_id));
            }
            if let Some(agent_type) = self.agent_type.as_deref()
                && !object.contains_key("agentType")
            {
                object.insert("agentType".to_owned(), Value::from(agent_type));
            }
        }
        self.inner.run_hook(name, event)
    }

    fn hooks_enabled(&self) -> bool {
        self.inner.hooks_enabled()
    }

    fn has_hooks(&self, name: &str) -> bool {
        self.inner.has_hooks(name)
    }

    fn tool_requires_approval(&self, tool: &str) -> bool {
        self.inner.tool_requires_approval(tool)
    }

    fn within_plans_dir(&self, tool: &str, input: &Value) -> bool {
        self.inner.within_plans_dir(tool, input)
    }

    fn emit(&mut self, event: MeowEvent) {
        {
            let mut observations = self.observations.borrow_mut();
            match &event.payload {
                meow_events::EventPayload::ToolStarted(started) => {
                    observations.note_tool_started(&started.call_id, &started.tool, &started.input);
                }
                meow_events::EventPayload::ToolFinished(finished) => {
                    observations.note_tool_finished(&finished.call_id, finished.ok);
                }
                meow_events::EventPayload::FileChanged(change) => {
                    observations.note_file_changed(&change.path);
                }
                _ => {}
            }
        }
        self.inner
            .emit(MeowEvent::with_meta(event.payload, self.meta.clone()));
    }

    fn now_ms(&self) -> f64 {
        self.inner.now_ms()
    }

    fn now_iso(&mut self) -> String {
        self.inner.now_iso()
    }

    fn next_uuid(&mut self) -> String {
        self.inner.next_uuid()
    }

    fn aborted(&self) -> bool {
        self.inner.aborted()
            || self
                .cancel
                .as_ref()
                .is_some_and(meow_providers::net::CancelToken::is_cancelled)
    }

    fn cancel_token(&self) -> Option<meow_providers::net::CancelToken> {
        self.cancel.clone().or_else(|| self.inner.cancel_token())
    }

    fn take_steer_messages(&mut self) -> Vec<SubagentSteer> {
        self.steer
            .as_ref()
            .map(|receiver| receiver.try_iter().collect())
            .unwrap_or_default()
    }

    fn take_manual_compaction(&mut self) -> bool {
        self.inner.take_manual_compaction()
    }

    fn note_context_usage(&mut self, usage: ContextUsageSnapshot) {
        self.inner.note_context_usage(usage);
    }

    fn background_subagents_live(&self) -> u32 {
        self.inner.background_subagents_live()
    }

    fn resolve_subagent_provider(&self, provider_id: &str) -> Option<Value> {
        self.inner.resolve_subagent_provider(provider_id)
    }

    fn child_cancel(&mut self, agent_id: &str) -> Option<meow_providers::net::CancelToken> {
        self.inner.child_cancel(agent_id)
    }

    fn child_steer(&mut self, agent_id: &str) -> Option<std::sync::mpsc::Receiver<SubagentSteer>> {
        self.inner.child_steer(agent_id)
    }

    fn child_finished(&mut self, agent_id: &str) {
        self.inner.child_finished(agent_id);
    }

    fn steer_delivered(&mut self, steer: &SubagentSteer) {
        // 事件源自子 runtime：sessionId 是子会话 id，父会话 id 在 meta 里补。
        let session_id = self.meta.agent_id.clone().unwrap_or_default();
        self.emit(MeowEvent::new(
            meow_events::EventPayload::SubagentSteerDelivered(
                meow_events::SubagentSteerDelivered {
                    session_id,
                    steer_id: steer.id.clone(),
                    text: steer.text.clone(),
                },
            ),
        ));
    }

    fn steer_dropped(&mut self, steer: &SubagentSteer, reason: meow_events::SteerDropReason) {
        let session_id = self.meta.agent_id.clone().unwrap_or_default();
        self.emit(MeowEvent::new(
            meow_events::EventPayload::SubagentSteerDropped(meow_events::SubagentSteerDropped {
                session_id,
                steer_id: steer.id.clone(),
                text: steer.text.clone(),
                reason,
            }),
        ));
    }

    fn client(&self) -> Client {
        self.inner.client()
    }

    fn approve(
        &mut self,
        request: &crate::approval::ApprovalRequest,
    ) -> crate::approval::ApprovalDecision {
        // 桥接进 `ApprovalBroker` 的快照只有 ApprovalRequest：把来源 meta 一并带上，
        // 否则 `/session` 对账会按子 sessionId 重建出父会话匹配不到的审批。
        let mut scoped = request.clone();
        scoped.parent_session_id = self
            .meta
            .parent_session_id
            .clone()
            .or(scoped.parent_session_id);
        scoped.agent_id = self.meta.agent_id.clone().or(scoped.agent_id);
        scoped.agent_description = self
            .meta
            .agent_description
            .clone()
            .or(scoped.agent_description);
        self.inner.approve(&scoped)
    }

    fn task_config(&self) -> Option<TaskConfig> {
        self.task_config.clone()
    }

    fn chat_mode(&self) -> &str {
        self.inner.chat_mode()
    }

    fn subagent_role_config(&self, agent_type: &str) -> Option<SubagentRoleConfig> {
        self.inner.subagent_role_config(agent_type)
    }

    fn create_subagent_store(
        &mut self,
        path: &Path,
        cwd: &str,
        options: &CreateOptions,
    ) -> Result<SessionStore, String> {
        self.inner.create_subagent_store(path, cwd, options)
    }
}

/// 回合累计（`turnUsageTotals`）：只累计主对话。
#[derive(Debug, Clone, Copy, Default)]
struct Totals {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

impl Totals {
    fn add(&mut self, usage: &TokenUsage) {
        self.input += usage.input_tokens.unwrap_or_default() as u64;
        self.output += usage.output_tokens.unwrap_or_default() as u64;
        self.cache_read += usage.cache_read_tokens.unwrap_or_default() as u64;
        self.cache_write += usage.cache_write_tokens.unwrap_or_default() as u64;
    }

    fn into_totals(self) -> TurnUsageTotals {
        TurnUsageTotals {
            input_tokens: meow_events::JsNumber::from(self.input as f64),
            output_tokens: meow_events::JsNumber::from(self.output as f64),
            cache_read_tokens: meow_events::JsNumber::from(self.cache_read as f64),
            cache_write_tokens: meow_events::JsNumber::from(self.cache_write as f64),
            total_tokens: meow_events::JsNumber::from((self.input + self.output) as f64),
        }
    }
}

/// `appendUsage` 的条目形状（`runtime.ts:5201`）。
fn usage_entry_value(
    usage: &TokenUsage,
    round_id: &str,
    turn_id: &str,
    provider: &Value,
    tokens_per_second: Option<f64>,
) -> meow_session::json::JsValue {
    let mut object = meow_session::json::JsObject::new();
    if let Some(value) = usage.input_tokens {
        object.set(
            "inputTokens",
            meow_session::json::JsValue::from(value as f64),
        );
    }
    if let Some(value) = usage.uncached_input_tokens {
        object.set(
            "uncachedInputTokens",
            meow_session::json::JsValue::from(value as f64),
        );
    }
    if let Some(value) = usage.output_tokens {
        object.set(
            "outputTokens",
            meow_session::json::JsValue::from(value as f64),
        );
    }
    if let Some(value) = usage.cache_read_tokens {
        object.set(
            "cacheReadTokens",
            meow_session::json::JsValue::from(value as f64),
        );
    }
    if let Some(value) = usage.cache_write_tokens {
        object.set(
            "cacheWriteTokens",
            meow_session::json::JsValue::from(value as f64),
        );
    }
    object.set("source", meow_session::json::JsValue::from("chat"));
    if let Some(speed) = tokens_per_second {
        object.set("tokensPerSecond", meow_session::json::JsValue::from(speed));
    }
    object.set("roundId", meow_session::json::JsValue::from(round_id));
    object.set("turnId", meow_session::json::JsValue::from(turn_id));
    object.set(
        "providerId",
        meow_session::json::JsValue::from(
            provider
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
    );
    object.set(
        "model",
        meow_session::json::JsValue::from(
            provider
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
    );
    meow_session::json::JsValue::Object(object)
}

/// 审阅记录的一个文件快照（Node `captureBefore`）。
struct ReviewCapture {
    target: String,
    file: PathBuf,
    before: Option<String>,
}

fn capture_review_targets(
    workspace: &std::path::Path,
    tool: &str,
    input: &Value,
    allow_outside: bool,
) -> Vec<ReviewCapture> {
    let mut captures = Vec::new();
    for target in crate::approval::writable_paths(tool, input) {
        let Ok(file) =
            meow_tool_read::paths::resolve_tool_path(workspace, &target, allow_outside, &[])
        else {
            continue;
        };
        let display = meow_tool_read::paths::display_path(workspace, &file);
        let before = match std::fs::read_to_string(&file) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => continue,
        };
        captures.push(ReviewCapture {
            target: display,
            file,
            before,
        });
    }
    captures
}

/// 审阅面板的操作类型（Node `fileChangeOperation`）。
fn file_change_operation(tool: &str) -> meow_events::FileOperation {
    match tool {
        "write_file" => meow_events::FileOperation::WriteFile,
        "delete_file" => meow_events::FileOperation::DeleteFile,
        "move_file" => meow_events::FileOperation::MoveFile,
        _ => meow_events::FileOperation::EditFile,
    }
}

fn file_change_operation_name(tool: &str) -> &'static str {
    match tool {
        "write_file" => "write_file",
        "delete_file" => "delete_file",
        "move_file" => "move_file",
        _ => "edit_file",
    }
}

fn to_js(value: &Value) -> meow_session::json::JsValue {
    meow_session::json::JsValue::parse(&value.to_string())
        .unwrap_or(meow_session::json::JsValue::Null)
}

fn message_value(message: &AssistantMessage, thinking_ms: Option<f64>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("role".to_owned(), Value::from(message.role.as_str()));
    object.insert(
        "content".to_owned(),
        match &message.content {
            Some(content) => Value::from(content.as_str()),
            None => Value::Null,
        },
    );
    if let Some(reasoning) = &message.reasoning {
        object.insert("reasoning".to_owned(), Value::from(reasoning.as_str()));
    }
    if let Some(calls) = &message.tool_calls {
        object.insert(
            "tool_calls".to_owned(),
            serde_json::to_value(calls).unwrap_or(Value::Null),
        );
    }
    if message.reasoning.is_some() {
        if let Some(ms) = thinking_ms {
            object.insert("thinkingMs".to_owned(), serde_json::json!(ms));
        }
    }
    Value::Object(object)
}

fn parse_arguments(arguments: &str) -> Value {
    serde_json::from_str(arguments).unwrap_or_else(|_| Value::Object(Default::default()))
}

/// 流式帧的轻量解析：正文增量、工具调用进度、实时用量。
///
/// 只覆盖 chat-completions 的 delta 形状（`fixtures/turn/` 用的协议）；其它协议的进度
/// 采样等 `meow-core` 接第二个协议时再补。
struct FrameCollector {
    session_id: String,
    round_id: String,
    turn_id: String,
    tracker: meow_providers::model_request::ProgressTracker,
    closed: Vec<bool>,
    saw_output: bool,
    calls: Vec<PartialCall>,
    last_progress_key: String,
    last_progress_chars: usize,
    /// 是否允许流中提前执行只读工具（有 tool_call hook 时关闭）。
    early_enabled: bool,
}

#[derive(Default, Clone)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl FrameCollector {
    fn new(
        session_id: &str,
        protocol: Protocol,
        round_id: &str,
        turn_id: &str,
        early_enabled: bool,
    ) -> Self {
        Self {
            session_id: session_id.to_owned(),
            round_id: round_id.to_owned(),
            turn_id: turn_id.to_owned(),
            tracker: meow_providers::model_request::ProgressTracker::new(protocol),
            closed: Vec::new(),
            saw_output: false,
            calls: Vec::new(),
            last_progress_key: String::new(),
            last_progress_chars: 0,
            early_enabled,
        }
    }

    /// `on_frame(data)`：返回值 = 这一帧有没有新内容（`ProgressTracker` 的口径）。
    ///
    /// 只读调用在参数闭合时就落 `tool_call_started`（Node 的 `midstreamToolExec`），
    /// 所以这一步需要 `SessionLog`。写失败记进 `write_error`，等流结束再收尾。
    /// 参数都是流式处理必须的独立出口（事件、日志、提前执行的调用、partial 草稿、时钟）。
    #[allow(clippy::too_many_arguments)]
    fn on_frame(
        &mut self,
        data: &str,
        out: &mut Vec<MeowEvent>,
        log: &mut SessionLog<'_>,
        early: &mut Vec<ToolCallInput>,
        write_error: &mut Option<String>,
        clock: &dyn TurnHost,
        state: &mut TurnState,
    ) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return false;
        };
        let mut progress = false;

        // 正文 / 思考增量（OpenAI chat completions）
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let Some(delta) = choice.get("delta") else {
                    continue;
                };
                if let Some(content) = delta.get("content").and_then(Value::as_str) {
                    if !content.is_empty() {
                        self.push_content(content, out, log, clock, state);
                        progress = true;
                    }
                }
                if let Some(reasoning) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(Value::as_str)
                {
                    if !reasoning.is_empty() {
                        self.push_reasoning(reasoning, out, log, clock, state);
                        progress = true;
                    }
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    if self.absorb_tool_calls(calls) {
                        progress = true;
                    }
                    if let Some(event) = self.take_progress_event(false) {
                        out.push(event);
                    }
                    // 参数闭合的只读调用：立刻落 tool_call_started（不等流结束）
                    self.start_closed_calls(log, early, write_error);
                }
            }
        }

        // Anthropic Messages：`content_block_*` 映射成同形的增量/工具参数
        if let Some(kind) = value.get("type").and_then(Value::as_str) {
            match kind {
                "content_block_start" => {
                    let block = value.get("content_block");
                    if block
                        .and_then(|block| block.get("type"))
                        .and_then(Value::as_str)
                        == Some("tool_use")
                    {
                        let index =
                            value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        while self.calls.len() <= index {
                            self.calls.push(PartialCall::default());
                        }
                        let call = &mut self.calls[index];
                        if let Some(id) = block
                            .and_then(|block| block.get("id"))
                            .and_then(Value::as_str)
                        {
                            if !id.is_empty() {
                                call.id = id.to_owned();
                                progress = true;
                            }
                        }
                        if let Some(name) = block
                            .and_then(|block| block.get("name"))
                            .and_then(Value::as_str)
                        {
                            if !name.is_empty() {
                                call.name = name.to_owned();
                                progress = true;
                            }
                        }
                    }
                }
                "content_block_delta" => {
                    let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(delta) = value.get("delta") {
                        match delta.get("type").and_then(Value::as_str) {
                            Some("text_delta") => {
                                if let Some(text) = delta
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.is_empty())
                                {
                                    self.push_content(text, out, log, clock, state);
                                    progress = true;
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(thinking) = delta
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.is_empty())
                                {
                                    self.push_reasoning(thinking, out, log, clock, state);
                                    progress = true;
                                }
                            }
                            Some("input_json_delta") => {
                                if let Some(partial) = delta
                                    .get("partial_json")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.is_empty())
                                {
                                    while self.calls.len() <= index {
                                        self.calls.push(PartialCall::default());
                                    }
                                    self.calls[index].arguments.push_str(partial);
                                    progress = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "content_block_stop" => {
                    if let Some(event) = self.take_progress_event(false) {
                        out.push(event);
                    }
                    self.start_closed_calls(log, early, write_error);
                }
                _ => {}
            }
        }

        // OpenAI Responses：增量事件的字段名与 chat completions 不同，映射成同一套回调
        if let Some(kind) = value.get("type").and_then(Value::as_str) {
            match kind {
                "response.output_text.delta" => {
                    if let Some(text) = value
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        self.push_content(text, out, log, clock, state);
                        progress = true;
                    }
                }
                "response.reasoning_summary_text.delta" => {
                    if let Some(text) = value
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        self.push_reasoning(text, out, log, clock, state);
                        progress = true;
                    }
                }
                "response.output_item.added"
                    if value
                        .get("item")
                        .and_then(|item| item.get("type"))
                        .and_then(Value::as_str)
                        == Some("function_call") =>
                {
                    let item = value.get("item");
                    let mut call = PartialCall::default();
                    if let Some(id) = item
                        .and_then(|item| item.get("call_id"))
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                    {
                        call.id = id.to_owned();
                    }
                    if let Some(name) = item
                        .and_then(|item| item.get("name"))
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                    {
                        call.name = name.to_owned();
                    }
                    if let Some(arguments) = item
                        .and_then(|item| item.get("arguments"))
                        .and_then(Value::as_str)
                    {
                        call.arguments.push_str(arguments);
                    }
                    self.calls.push(call);
                    progress = true;
                }
                "response.function_call_arguments.delta" => {
                    if let Some(delta) = value
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty())
                    {
                        if let Some(call) = self.calls.last_mut() {
                            call.arguments.push_str(delta);
                            progress = true;
                        }
                    }
                }
                "response.output_item.done"
                    if value
                        .get("item")
                        .and_then(|item| item.get("type"))
                        .and_then(Value::as_str)
                        == Some("function_call") =>
                {
                    if let Some(arguments) = value
                        .get("item")
                        .and_then(|item| item.get("arguments"))
                        .and_then(Value::as_str)
                    {
                        if let Some(call) = self.calls.last_mut() {
                            // 有的网关只给 done 里的完整参数：缺的部分补齐
                            if arguments.len() > call.arguments.len() {
                                call.arguments = arguments.to_owned();
                                progress = true;
                            }
                        }
                    }
                    if let Some(event) = self.take_progress_event(false) {
                        out.push(event);
                    }
                    self.start_closed_calls(log, early, write_error);
                }
                _ => {}
            }
        }

        // 实时用量：`onUsage` 在 provider 里按帧回调
        if let Some(raw) = value.get("usage").filter(|usage| usage.is_object()) {
            let usage = meow_providers::chat_completions::derive_usage(raw);
            out.push(events::usage_live(&self.session_id, &self.round_id, &usage));
        }

        // 帧预算判定交给 provider 的 ProgressTracker（与 Node 同口径）
        let tracker_progress = self.tracker.on_frame(data);
        progress || tracker_progress
    }

    /// 一段正文增量：记首个增量时刻、追加半截草稿、发 `assistant_delta`。
    fn push_content(
        &mut self,
        content: &str,
        out: &mut Vec<MeowEvent>,
        log: &mut SessionLog<'_>,
        clock: &dyn TurnHost,
        state: &mut TurnState,
    ) {
        self.saw_output = true;
        let now = clock.now_ms();
        mark_first_delta_at(state, now);
        append_partial_delta(now, log, state, false, content);
        // 首个正文增量 = 思考结束：这一条才带 thinkingMs
        let settled = match (state.thinking_started_at, state.thinking_ms) {
            (Some(started), None) => {
                let ms = (clock.now_ms() - started).max(0.0);
                state.thinking_ms = Some(ms);
                Some(ms)
            }
            _ => None,
        };
        out.push(match settled {
            Some(ms) => meow_events::MeowEvent::new(meow_events::EventPayload::AssistantDelta(
                meow_events::AssistantDelta {
                    session_id: self.session_id.clone(),
                    delta: content.to_owned(),
                    thinking_ms: Some(meow_events::JsNumber::from(ms)),
                },
            )),
            None => events::assistant_delta(&self.session_id, content),
        });
    }

    /// 一段思考增量：记首个增量时刻、追加半截草稿、发 `thinking_delta`。
    fn push_reasoning(
        &mut self,
        reasoning: &str,
        out: &mut Vec<MeowEvent>,
        log: &mut SessionLog<'_>,
        clock: &dyn TurnHost,
        state: &mut TurnState,
    ) {
        self.saw_output = true;
        if state.thinking_started_at.is_none() {
            let now = clock.now_ms();
            state.thinking_started_at = Some(now);
            mark_first_delta_at(state, now);
        }
        let now = clock.now_ms();
        mark_first_delta_at(state, now);
        append_partial_delta(now, log, state, true, reasoning);
        out.push(meow_events::MeowEvent::new(
            meow_events::EventPayload::ThinkingDelta(meow_events::ThinkingDelta {
                session_id: self.session_id.clone(),
                delta: reasoning.to_owned(),
            }),
        ));
    }

    /// 参数已闭合的只读调用：立刻落 `tool_call_started`（不等流结束）。
    fn start_closed_calls(
        &mut self,
        log: &mut SessionLog<'_>,
        early: &mut Vec<ToolCallInput>,
        write_error: &mut Option<String>,
    ) {
        if !self.early_enabled {
            return;
        }
        for index in self.close_ready_calls() {
            let call = &self.calls[index];
            let already = early
                .iter()
                .any(|started: &ToolCallInput| started.id == call.id);
            if already {
                continue;
            }
            let input = meow_session::json::JsValue::parse(&call.arguments)
                .unwrap_or_else(|_| meow_session::json::JsValue::Object(Default::default()));
            if let Err(error) = log.tool_call_started(&self.turn_id, &call.id, &call.name, &input) {
                *write_error = Some(error.to_string());
                continue;
            }
            early.push(ToolCallInput {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
        }
    }

    fn absorb_tool_calls(&mut self, deltas: &[Value]) -> bool {
        let mut changed = false;
        for delta in deltas {
            let index = delta.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            while self.calls.len() <= index {
                self.calls.push(PartialCall::default());
            }
            let call = &mut self.calls[index];
            if let Some(id) = delta.get("id").and_then(Value::as_str) {
                if !id.is_empty() && call.id != id {
                    call.id = id.to_owned();
                    changed = true;
                }
            }
            if let Some(function) = delta.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    if !name.is_empty() && call.name != name {
                        call.name = name.to_owned();
                        changed = true;
                    }
                }
                if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                    if !arguments.is_empty() {
                        call.arguments.push_str(arguments);
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// 两层节流（provider 的 sampler + agent-loop 的 512 字符闸）。
    fn take_progress_event(&mut self, force: bool) -> Option<MeowEvent> {
        let names: Vec<String> = self
            .calls
            .iter()
            .map(|call| call.name.clone())
            .filter(|name| !name.is_empty())
            .collect();
        let chars: usize = self
            .calls
            .iter()
            .map(|call| call.arguments.chars().count())
            .sum();
        let key = format!(
            "{}|{}",
            self.calls.len(),
            self.calls
                .last()
                .map(|call| call.name.as_str())
                .unwrap_or_default()
        );
        if !force
            && !self.last_progress_key.is_empty()
            && key == self.last_progress_key
            && chars.saturating_sub(self.last_progress_chars) < 512
        {
            return None;
        }
        self.last_progress_key = key;
        self.last_progress_chars = chars;
        let path = self
            .calls
            .iter()
            .find_map(|call| partial_path(&call.arguments));
        let tool = names.last().cloned();
        Some(events::tool_call_progress(
            &self.session_id,
            self.calls.len() as u64,
            tool.as_deref(),
            if names.is_empty() { None } else { Some(names) },
            path.as_deref(),
            Some(chars as u64),
        ))
    }
}

impl FrameCollector {
    /// 参数已闭合的只读调用（`isToolCallComplete` + `isParallelSafe`）。
    fn close_ready_calls(&mut self) -> Vec<usize> {
        let mut ready = Vec::new();
        for index in 0..self.calls.len() {
            if self.closed.get(index).copied().unwrap_or(false) {
                continue;
            }
            let call = &self.calls[index];
            if call.id.is_empty() || call.name.is_empty() || call.arguments.trim().is_empty() {
                continue;
            }
            if !tools::READ_ONLY_PARALLEL_TOOLS.contains(&call.name.as_str()) {
                continue;
            }
            if serde_json::from_str::<Value>(&call.arguments).is_err() {
                continue;
            }
            while self.closed.len() <= index {
                self.closed.push(false);
            }
            self.closed[index] = true;
            ready.push(index);
        }
        ready
    }
}

/// `readPartialPath`：从可能没流完的 JSON 参数里读 `path` / `file_path`。
fn partial_path(arguments: &str) -> Option<String> {
    let bytes = arguments.as_bytes();
    for key in ["\"path\"", "\"file_path\""] {
        let Some(start) = arguments.find(key) else {
            continue;
        };
        let mut index = start + key.len();
        while index < bytes.len() && (bytes[index] as char).is_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b':' {
            continue;
        }
        index += 1;
        while index < bytes.len() && (bytes[index] as char).is_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'"' {
            continue;
        }
        index += 1;
        let mut out = String::new();
        let mut closed = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte == b'\\' {
                let next = *bytes.get(index + 1)?;
                out.push(match next {
                    b'n' => '\n',
                    b't' => '\t',
                    b'r' => '\r',
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    other => other as char,
                });
                index += 2;
                continue;
            }
            if byte == b'"' {
                closed = true;
                break;
            }
            out.push(byte as char);
            index += 1;
        }
        if closed && !out.trim().is_empty() {
            return Some(out);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_fallback_keeps_options_when_question_text_is_missing() {
        let questions = ask_questions(&serde_json::json!({
            "questions": [{ "options": [{ "label": "方案一", "description": "更稳妥" }, { "label": "方案二" }] }],
        }));
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].question, "请补充说明你的需求");
        assert_eq!(questions[0].options, vec!["方案一", "方案二"]);
        assert_eq!(
            questions[0].descriptions.as_deref(),
            Some(["更稳妥".to_owned(), String::new()].as_slice())
        );
        // 完全空输入仍然给纯文本卡片
        let empty = ask_questions(&serde_json::json!({}));
        assert_eq!(empty[0].options, Vec::<String>::new());
    }

    #[test]
    fn classifies_empty_reasoning_output_limit_errors() {
        use meow_providers::net::NetError;
        let vendor = NetError::Transport(
            "商汤小浣熊: an empty reply (the model answered nothing; try again) - cut at its length, the whole output spent on reasoning (the request's limit was 8192 tokens: raise max_tokens in the agent, or ask for less reasoning)"
                .to_owned(),
        );
        assert!(is_empty_reasoning_output_limit(&vendor));
        // 参数校验 / 纯传输空响应不能误判成输出上限
        assert!(!is_empty_reasoning_output_limit(&NetError::Request {
            status: 400,
            body: "max_tokens is too large".to_owned(),
        }));
        assert!(!is_empty_reasoning_output_limit(&NetError::Transport(
            "Empty reply from server".to_owned(),
        )));
        assert!(!is_empty_reasoning_output_limit(&NetError::Transport(
            "max_tokens range validation failed".to_owned(),
        )));
    }

    #[test]
    fn reasoning_effort_is_ignored_when_provider_levels_reject_it() {
        let mut allowed = json!({ "reasoningLevels": ["low", "high"] });
        apply_reasoning_effort(&mut allowed, Some(" high "));
        assert_eq!(allowed["reasoningEffort"], "high");

        let mut rejected = json!({ "reasoningLevels": ["low", "high"] });
        apply_reasoning_effort(&mut rejected, Some("max"));
        assert!(rejected.get("reasoningEffort").is_none());

        // 没声明 reasoningLevels 或空数组：照 Node `!length` 的口径直接接受。
        let mut unlisted = json!({ "id": "p" });
        apply_reasoning_effort(&mut unlisted, Some("high"));
        assert_eq!(unlisted["reasoningEffort"], "high");
        let mut empty_levels = json!({ "reasoningLevels": [] });
        apply_reasoning_effort(&mut empty_levels, Some("high"));
        assert_eq!(empty_levels["reasoningEffort"], "high");
    }

    #[test]
    fn plan_validation_matches_the_node_messages() {
        use serde_json::json;
        assert_eq!(
            validate_plan_input(&json!({})).unwrap_err(),
            "steps must be a non-empty array."
        );
        let many = json!({ "steps": (0..13).map(|i| json!({"title": format!("s{i}"), "status": "pending"})).collect::<Vec<_>>() });
        assert_eq!(
            validate_plan_input(&many).unwrap_err(),
            "A plan can contain at most 12 steps."
        );
        assert_eq!(
            validate_plan_input(&json!({ "steps": [{"title": "  ", "status": "pending"}] }))
                .unwrap_err(),
            "Every plan step must have a non-empty title."
        );
        assert_eq!(
            validate_plan_input(&json!({ "steps": [{"title": "a"}] })).unwrap_err(),
            "Invalid plan step status: "
        );
        assert_eq!(
            validate_plan_input(&json!({ "steps": [{"title": "a", "status": "done"}] }))
                .unwrap_err(),
            "Invalid plan step status: done"
        );

        let (steps, explanation) = validate_plan_input(&json!({
            "steps": [
                { "title": " build ", "status": "in_progress" },
                { "title": "ship", "status": "cancelled" }
            ],
            "explanation": "  why  "
        }))
        .unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].title, "build");
        assert_eq!(explanation.as_deref(), Some("why"));
        assert_eq!(
            render_plan(&steps),
            "1. [in_progress] build
2. [cancelled] ship"
        );
        // 落盘键序：title → status
        let text = plan_steps_value(&steps).stringify().unwrap();
        assert_eq!(
            text,
            r#"[{"title":"build","status":"in_progress"},{"title":"ship","status":"cancelled"}]"#
        );
    }

    #[test]
    fn partial_path_reads_closed_strings_only() {
        assert_eq!(
            partial_path(r#"{"path":"a.txt"}"#).as_deref(),
            Some("a.txt")
        );
        assert_eq!(
            partial_path(r#"{"file_path":"src/a.rs""#).as_deref(),
            Some("src/a.rs")
        );
        assert_eq!(partial_path(r#"{"path":"half"#), None);
        assert_eq!(partial_path(r#"{"path":""}"#), None);
    }

    fn summary(
        agent_id: &str,
        status: &str,
        description: &str,
        background: bool,
        stopped: bool,
    ) -> meow_session::SubagentSummary {
        meow_session::SubagentSummary {
            agent_id: agent_id.to_owned(),
            call_id: "call_1".to_owned(),
            description: description.to_owned(),
            status: status.to_owned(),
            started_at: "2026-01-01T00:00:00.000Z".to_owned(),
            agent_type: Some("general".to_owned()),
            background,
            ended_at: None,
            duration_ms: Some(4_400.0),
            error: None,
            stopped_at: stopped.then(|| "2026-01-01T00:01:00.000Z".to_owned()),
        }
    }

    #[test]
    fn list_receipt_matches_the_node_wording() {
        let empty = task::list_receipt(&[], &[], 0);
        assert_eq!(empty.output, "No subagents in this session.");
        assert!(empty.ok);

        let rows = task::list_receipt(
            &[
                summary("a-1", "completed", "scan the repo", false, false),
                summary("a-2", "running", "background sweep", true, false),
                summary("a-3", "aborted", "stopped one", false, true),
            ],
            &[],
            0,
        );
        assert_eq!(
            rows.output,
            "Subagents in this session (3 total, 0 running):
- a-1 [completed] scan the repo · general · 4s · resumable
- a-2 [interrupted] background sweep (background) · general · 4s · resumable
- a-3 [aborted] stopped one · general · 4s · stopped"
        );
        assert!(rows.ok);
    }

    /// 后台子 Agent 的完成结算：条目 / 事件 / 注记三件套一次组装好。
    #[test]
    fn background_completion_builds_the_finished_entry_event_and_note() {
        use serde_json::json;
        let request = BackgroundSubagentRequest {
            parent_session_id: "parent".to_owned(),
            agent_id: "agent".to_owned(),
            call_id: "call-1".to_owned(),
            description: "background sweep".to_owned(),
            agent_type: "general".to_owned(),
            prompt: "sweep".to_owned(),
            started_at: "2026-01-01T00:00:00.000Z".to_owned(),
            started_at_ms: 0.0,
            initial_messages: Vec::new(),
            background: true,
            role: SubagentRoleConfig {
                provider: json!({}),
                system_prompt: String::new(),
                tools: Vec::new(),
                approval_mode: "auto".to_owned(),
                deny_host_writes: false,
            },
            child_path: PathBuf::from("agent.jsonl"),
            workspace: None,
            task_config: TaskConfig {
                profile_name: "standard".to_owned(),
                max_foreground: 1,
                budget: 0,
                max_depth: 1,
                depth: 1,
                sessions_dir: String::new(),
                trace_id: String::new(),
                allowed_roles: Vec::new(),
                plan_steps: Vec::new(),
            },
            trace_id: String::new(),
        };
        let completion = request.completion(
            SubagentStatus::Completed,
            "all done".to_owned(),
            None,
            "2026-01-01T00:00:05.000Z".to_owned(),
            5000,
            None,
        );
        let entry = completion.entry.stringify().expect("entry serializes");
        assert!(entry.contains("\"status\":\"completed\""), "{entry}");
        assert!(entry.contains("\"background\":true"), "{entry}");
        assert!(entry.contains("\"durationMs\":5000"), "{entry}");
        let event = completion.event.to_json_string();
        assert!(event.contains("\"type\":\"subagent_completed\""), "{event}");
        assert!(event.contains("\"agentId\":\"agent\""), "{event}");
        assert!(
            completion.note.contains("Background subagent"),
            "{}",
            completion.note
        );
        assert!(
            completion.note.contains("[agent id: agent]"),
            "{}",
            completion.note
        );
    }

    struct UnusedTransport;

    impl meow_providers::net::Transport for UnusedTransport {
        fn send<'a>(
            &'a self,
            _request: meow_providers::net::HttpRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            meow_providers::net::HttpResponse,
                            meow_providers::net::TransportError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { unimplemented!("client is not used by hook tests") })
        }
    }

    struct HookHost {
        hooks: Vec<String>,
        tool_call: Option<Value>,
        tool_result: Option<Value>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl HookHost {
        fn new(hooks: &[&str]) -> Self {
            Self {
                hooks: hooks.iter().map(|name| (*name).to_owned()).collect(),
                tool_call: None,
                tool_result: None,
                calls: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl TurnHost for HookHost {
        fn run_hook(&self, name: &str, _event: Value) -> Option<Value> {
            self.calls.borrow_mut().push(name.to_owned());
            match name {
                "tool_call" => self.tool_call.clone(),
                "tool_result" => self.tool_result.clone(),
                _ => None,
            }
        }

        fn has_hooks(&self, name: &str) -> bool {
            self.hooks.iter().any(|item| item == name)
        }

        fn emit(&mut self, _event: MeowEvent) {}

        fn now_ms(&self) -> f64 {
            0.0
        }

        fn now_iso(&mut self) -> String {
            "2026-01-01T00:00:00.000Z".to_owned()
        }

        fn next_uuid(&mut self) -> String {
            "id".to_owned()
        }

        fn client(&self) -> Client {
            Client::new(std::sync::Arc::new(UnusedTransport))
        }
    }

    #[test]
    fn subagent_host_tags_approval_required_meta() {
        struct CaptureHost {
            events: std::cell::RefCell<Vec<String>>,
        }
        impl TurnHost for CaptureHost {
            fn emit(&mut self, event: MeowEvent) {
                self.events.borrow_mut().push(event.to_json_string());
            }
            fn now_ms(&self) -> f64 {
                0.0
            }
            fn now_iso(&mut self) -> String {
                "2026-01-01T00:00:00.000Z".to_owned()
            }
            fn next_uuid(&mut self) -> String {
                "id".to_owned()
            }
            fn client(&self) -> Client {
                Client::new(std::sync::Arc::new(UnusedTransport))
            }
        }
        let mut inner = CaptureHost {
            events: std::cell::RefCell::new(Vec::new()),
        };
        {
            let meta = AgentEventMeta {
                agent_id: Some("agent-1".to_owned()),
                parent_session_id: Some("parent-1".to_owned()),
                agent_description: Some("Implementer".to_owned()),
            };
            let mut child = SubagentHost::for_child(&mut inner, meta, None, None, None);
            let req = crate::approval::ApprovalRequest {
                call_id: "c1".to_owned(),
                session_id: "agent-1".to_owned(),
                workspace: Some("D:/work".to_owned()),
                tool: "run_command".to_owned(),
                input: json!({"command": "echo hi"}),
                diff: None,
                risk: None,
                stale: false,
                hook_reason: None,
                sandbox_escape: None,
                parent_session_id: None,
                agent_id: None,
                agent_description: None,
            };
            child.emit(crate::approval::approval_required_event(&req, None));
        }
        let events = inner.events.borrow();
        eprintln!("CAPTURED={}", events[0]);
        let value: Value = serde_json::from_str(&events[0]).unwrap();
        assert_eq!(value["agentId"], "agent-1");
        assert_eq!(value["parentSessionId"], "parent-1");
        assert_eq!(value["agentDescription"], "Implementer");
    }

    #[test]
    fn tool_call_hook_blocks_asks_and_rewrites() {
        let mut host = HookHost::new(&["tool_call"]);
        let mut call = ToolCallInput {
            id: "c1".to_owned(),
            name: "write_file".to_owned(),
            arguments: r#"{"path":"a.txt","content":"x"}"#.to_owned(),
        };
        let mut input = parse_arguments(&call.arguments);

        // block：原因拼进 Node 文案，不执行。
        host.tool_call = Some(json!({ "block": true, "reason": "no writes" }));
        let blocked = run_tool_call_hook(&host, "s1", &mut call, &mut input)
            .expect_err("blocked calls must return a tool outcome");
        assert_eq!(blocked.output, "Tool call blocked by plugin: no writes");
        assert!(!blocked.ok);

        // ask + 改写：参数先重校验，通过后后续审批/执行都使用改写后的入参。
        host.tool_call = Some(json!({
            "permission": "ask",
            "reason": "please confirm",
            "input": { "path": "b.txt", "content": "y" },
        }));
        let ask = run_tool_call_hook(&host, "s1", &mut call, &mut input)
            .expect("valid rewrite must proceed");
        assert_eq!(ask.as_deref(), Some("please confirm"));
        assert_eq!(input["path"], "b.txt");
        assert!(call.arguments.contains("b.txt"));

        // 改写 task 成非法参数：回 Node 的重校验拒绝文案。
        host.tool_call = Some(json!({ "input": { "description": "" } }));
        let mut task_call = ToolCallInput {
            id: "c2".to_owned(),
            name: "task".to_owned(),
            arguments: r#"{"description":"d"}"#.to_owned(),
        };
        let mut task_input = parse_arguments(&task_call.arguments);
        let invalid = run_tool_call_hook(&host, "s1", &mut task_call, &mut task_input)
            .expect_err("invalid rewrite must be rejected");
        assert!(
            invalid
                .output
                .contains("a tool_call hook rewrote the arguments into something invalid"),
            "{}",
            invalid.output
        );
    }

    #[test]
    fn tool_result_hook_rewrites_output_and_ok() {
        let mut host = HookHost::new(&["tool_result"]);
        host.tool_result = Some(json!({ "output": "rewritten", "ok": false }));
        let call = ToolCallInput {
            id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"a.txt"}"#.to_owned(),
        };
        let input = parse_arguments(&call.arguments);
        let mut outcome = crate::tools::ToolOutcome::text("original", true);
        apply_tool_result_hook(&host, "s1", &call, &input, &mut outcome);
        assert_eq!(outcome.output, "rewritten");
        assert!(!outcome.ok);
    }

    #[test]
    fn hooks_are_skipped_without_a_subscriber() {
        let mut host = HookHost::new(&[]);
        host.tool_call = Some(json!({ "block": true }));
        let mut call = ToolCallInput {
            id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"a.txt"}"#.to_owned(),
        };
        let mut input = parse_arguments(&call.arguments);
        assert!(run_tool_call_hook(&host, "s1", &mut call, &mut input).is_ok());
        assert!(host.calls.borrow().is_empty());
    }
}
