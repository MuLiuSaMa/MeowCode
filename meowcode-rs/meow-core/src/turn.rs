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
use crate::tools::{self, ToolCallInput, ToolRunner};
use std::path::PathBuf;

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
}

/// 宿主能力：事件出口、时钟、中止信号、id 源、模型传输。
pub trait TurnHost {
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

    /// 按 `agent_type` 装配子 Agent 的提示词 / 工具 / provider / 审批模式。
    fn subagent_role_config(&self, _agent_type: &str) -> Option<SubagentRoleConfig> {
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
    let mut task_state = task_config.as_ref().map(|config| TaskState {
        profile_name: config.profile_name.clone(),
        max_foreground: config.max_foreground,
        live_foreground: 0,
        live_background: 0,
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

    host.emit(events::message_start(&plan.session_id, &plan.text, None));
    host.emit(events::checkpoint_created(
        &plan.session_id,
        &checkpoint.id,
        &plan.turn_id,
        checkpoint.has_snapshot,
        checkpoint.label.as_deref(),
    ));

    let mut messages = plan.messages.clone();
    messages.push(user_message(plan));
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
    let protocol = Protocol::parse(plan.provider.get("protocol").and_then(Value::as_str));
    let model = plan
        .provider
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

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
            escalated_provider(&plan.provider)
        } else {
            plan.provider.clone()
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
        let request_provider = prepared.provider;
        // 请求前置记录（`runtime.ts:4970` → `noteRequestStart`）：实际发送的 tools + system 指纹
        let provider_id = provider_field(&request_provider, "id");
        let baseline = state.governance.begin_request(
            &request_provider,
            &messages,
            &plan.tools,
            host.prefix_baseline(&plan.session_id, provider_id),
            host.prefix_clock_ms(),
        );
        host.store_prefix_baseline(&plan.session_id, provider_id, baseline);
        let request = build_stream_request(
            &request_provider,
            &messages,
            &plan.tools,
            &BuildOptions::default(),
        );

        // 断流重连（`agent-loop.ts:368-446`）：每次尝试都重新判定安全边界 —— 出过字或
        // 工具已经开始执行就不自动重连（重发会重复输出 / 重复副作用）。每次尝试是一个新的
        // `stream()`：新 roundId、新采集器、新事件缓冲，上一轮没等到 `recordUsage` 的样本
        // 先撤回（溢出失败那一轮没有 usage，重发前必须把它标掉）。
        let mut reconnect_attempts = 0usize;
        let (round_id, outcome, early) = 'attempt: loop {
            let attempt_id = host.next_uuid();
            let mut collector =
                FrameCollector::new(&plan.session_id, protocol, &attempt_id, &plan.turn_id);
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
            let result = {
                let client = host.client();
                let clock: &dyn TurnHost = &*host;
                let turn_state: &mut TurnState = &mut state;
                client
                    .stream_model(
                        &request,
                        protocol,
                        false,
                        &SendOptions::default(),
                        &mut |data| {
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
                        },
                    )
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
                    let can_retry = reconnect_attempts < RECONNECT_DELAYS_MS.len()
                        && !collector.saw_output
                        && early.is_empty()
                        && !host.aborted()
                        && !compaction_hook::is_context_overflow(&error)
                        && is_reconnectable_stream_error(&error);
                    if can_retry {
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
                            provider: &plan.provider,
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
                        let raw_protocol = provider_field(&plan.provider, "protocol");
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
                        crate::escalation::digest(host, log, &plan.provider, &messages).await
                    {
                        state.escalation = outcome.stage;
                        // 纪要改变了后续请求的组成，真实用量锚点随之失效。
                        state.governance.clear_usage_anchor();
                        messages = outcome.messages;
                        continue 'round;
                    }
                    // 误判护栏：声明了窗口但输入远小于窗口时，「溢出」多半是参数被拒的
                    // 措辞撞上了关键词 —— 压缩救不了还白丢历史，直接把真实错误抛出去。
                    let declared_window = plan
                        .provider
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
                            provider: &plan.provider,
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
            for (call, outcome) in tools::run_batch(runner, &runnable) {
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
            let usage_entry = usage_entry_value(usage, &round_id, &plan.turn_id, plan, round_speed);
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
                    provider: &plan.provider,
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
        // 本批 afterToolCall 产生的门禁落账：工具消息先落盘，门禁报告排在它后面
        let mut batch_gate_reports: Vec<GovernanceGateReport> = Vec::new();
        for call in &remaining {
            let input = parse_arguments(&call.arguments);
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

            // 审批：ask 模式下写类工具逐条问（registerApproval + settleApproval）
            let mut decision = crate::approval::ApprovalDecision::Approved;
            let mut preview = None;
            if plan.approval_mode == "ask" && crate::approval::requires_approval(&call.name) {
                let workspace = plan.workspace.as_deref().map(std::path::Path::new);
                preview = workspace.and_then(|workspace| {
                    crate::approval::preview_diff(&call.name, &input, workspace)
                });
                let request = crate::approval::ApprovalRequest {
                    call_id: call.id.clone(),
                    session_id: plan.session_id.clone(),
                    workspace: plan.workspace.clone(),
                    tool: call.name.clone(),
                    input: input.clone(),
                    diff: preview.clone(),
                };
                if let Err(error) = log.approval_requested(
                    &plan.turn_id,
                    &call.id,
                    &call.name,
                    &to_js(&input),
                    preview.as_deref(),
                ) {
                    return fail(host, log, plan, &mut state, error.to_string());
                }
                host.emit(crate::approval::approval_required_event(
                    &request,
                    preview.as_deref(),
                ));
                decision = host.approve(&request);
                if let Err(error) = log.approval(
                    &call.id,
                    &call.name,
                    &to_js(&input),
                    decision.is_approved(),
                    &plan.turn_id,
                    None,
                ) {
                    return fail(host, log, plan, &mut state, error.to_string());
                }
                host.emit(crate::approval::approval_resolved_event(
                    &plan.session_id,
                    &call.id,
                    &decision,
                ));
            }

            let outcome = match &decision {
                crate::approval::ApprovalDecision::Approved if call.name == "task" => {
                    match (task_config.as_ref(), task_state.as_mut()) {
                        (Some(config), Some(task_state)) => {
                            match run_task_call(host, log, runner, plan, config, task_state, call)
                                .await
                            {
                                Ok(outcome) => outcome,
                                Err(message) => return fail(host, log, plan, &mut state, message),
                            }
                        }
                        _ => runner.execute(call),
                    }
                }
                crate::approval::ApprovalDecision::Approved => {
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
                    match crate::sandbox_escape::run_with_escape(host, log, &context, |bypass| {
                        runner.execute_sandbox_override(call, bypass)
                    }) {
                        Ok(outcome) => outcome,
                        Err(error) => return fail(host, log, plan, &mut state, error.to_string()),
                    }
                }
                crate::approval::ApprovalDecision::Denied { feedback } => {
                    crate::tools::ToolOutcome::text(
                        crate::approval::refusal_text(feedback.as_deref()),
                        false,
                    )
                }
            };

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
                    } => log.approval_requested(
                        &plan.turn_id,
                        &call_id,
                        &tool,
                        &to_js(&input),
                        diff.as_deref(),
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

            // 写类工具：落 file_change 条目并发 file_changed
            if decision.is_approved() {
                if let (Some(path), Some(diff)) = (
                    input.get("path").and_then(Value::as_str),
                    preview.as_deref(),
                ) {
                    let stats = meow_edit::count_diff_stats(diff);
                    match state.files.iter_mut().find(|file| file.0 == path) {
                        Some(existing) => {
                            existing.1 += stats.added as u64;
                            existing.2 += stats.removed as u64;
                        }
                        None => state.files.push((
                            path.to_owned(),
                            stats.added as u64,
                            stats.removed as u64,
                        )),
                    }
                    if let Err(error) = log.file_change(path, &call.name, diff) {
                        return fail(host, log, plan, &mut state, error.to_string());
                    }
                    let operation = match call.name.as_str() {
                        "write_file" => meow_events::FileOperation::WriteFile,
                        "edit_file" => meow_events::FileOperation::EditFile,
                        "delete_file" => meow_events::FileOperation::DeleteFile,
                        "move_file" => meow_events::FileOperation::MoveFile,
                        _ => meow_events::FileOperation::WriteFile,
                    };
                    host.emit(meow_events::MeowEvent::new(
                        meow_events::EventPayload::FileChanged(meow_events::FileChanged {
                            session_id: plan.session_id.clone(),
                            call_id: Some(call.id.clone()),
                            path: path.to_owned(),
                            operation,
                            added: Some(meow_events::JsNumber::from(stats.added as f64)),
                            removed: Some(meow_events::JsNumber::from(stats.removed as f64)),
                        }),
                    ));
                }
            }

            emit_tool_output(host, &plan.session_id, &call.id, &outcome);
            host.emit(events::tool_finished(
                &plan.session_id,
                &call.id,
                outcome.ok,
            ));
            if let Some(report) = governance_after_tool(host, call, &input) {
                batch_gate_reports.push(report);
            }
            tool_results.push((call.clone(), outcome));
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

/// 断流重连：每次重连前的等待（`agent-loop.ts:128`），共 4 次机会。
const RECONNECT_DELAYS_MS: [f64; 4] = [2_000.0, 4_000.0, 8_000.0, 16_000.0];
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

/// 输出被 max_tokens 截断后的自动续写次数（对齐 Claude Code 的 3 次）。
const MAX_OUTPUT_LIMIT_RECOVERIES: u32 = 3;
/// 首次撞输出上限后，本回合后续请求升到的输出上限；仍受上下文窗口 clamp。
const ESCALATED_OUTPUT_TOKENS: f64 = 64_000.0;
const OUTPUT_LIMIT_RESUME_NOTE: &str = "[meowcode] Output token limit hit. Resume directly — no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened. Break remaining work into smaller pieces.";
const OUTPUT_TRUNCATED_NOTE: &str =
    "Response truncated: the model reached its output token limit. Send \"continue\" to resume.";
const TRUNCATED_TOOL_OUTPUT: &str =
    "Tool call not executed: the model response was truncated by the output token limit.";
const TRUNCATED_TOOL_NOTE: &str =
    "Response truncated during a tool call; nothing was executed. Please retry.";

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

/// `mapSubagentStatus`（`runtime.ts:7459`）：子回合终态 → 子 Agent 索引状态。
fn map_subagent_status(turn_status: &str, parent_aborted: bool) -> SubagentStatus {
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
    // 子 Agent 的 turn id 在 `child.prompt` 开头生成（`runPrompt` 的第一条 randomUUID）。
    let child_turn_id = host.next_uuid();
    let child_plan = TurnPlan {
        session_id: dispatch.agent_id.clone(),
        turn_id: child_turn_id,
        text: dispatch.prompt.clone(),
        // 子 Agent 的回合由 `task` 派发，不是排队项
        queue_id: None,
        provider: run.role.provider.clone(),
        messages: run.messages,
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
    let child_outcome = {
        let mut child_host = SubagentHost {
            inner: &mut *host,
            meta,
            task_config: Some(child_config),
            observations: observations.clone(),
        };
        let mut child_log = SessionLog::new(run.child_store);
        Box::pin(run_turn(
            &mut child_host,
            &mut child_log,
            runner,
            &child_plan,
        ))
        .await
    };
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
    let role = host
        .subagent_role_config(&header.agent_type)
        .or_else(|| host.subagent_role_config("general"))
        .ok_or_else(|| {
            format!(
                "agent_type \"{}\" is not wired in this runtime.",
                header.agent_type
            )
        })?;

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
pub async fn run_task_call(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    runner: &dyn ToolRunner,
    plan: &TurnPlan,
    config: &TaskConfig,
    state: &mut TaskState,
    call: &ToolCallInput,
) -> Result<crate::tools::ToolOutcome, String> {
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

    if dispatch.background {
        task::restore_start_failure(state);
        return Ok(task_outcome(unsupported_background_receipt()));
    }

    let agent_type = dispatch
        .agent_type
        .as_deref()
        .unwrap_or("general")
        .to_owned();
    let Some(role) = host.subagent_role_config(&agent_type) else {
        task::restore_start_failure(state);
        return Ok(task_outcome(task::start_failed_receipt(&format!(
            "agent_type \"{agent_type}\" is not wired in this runtime."
        ))));
    };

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

    // `switchSession` 后 `setApprovalMode` 落 session_settings，再落标题：键序 = Node 的 append。
    let prepared = (|| -> Result<(), meow_session::SessionError> {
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

    let messages = vec![json!({
        "role": "system",
        "content": role.system_prompt,
    })];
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
        TaskMode::Interrupt => crate::task::interrupt_receipt(&query),
        TaskMode::Stop => {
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
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            format!(
                "{}. [{}] {}",
                index + 1,
                plan_status_text(&step.status),
                step.title
            )
        })
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

fn plan_status_text(status: &meow_events::PlanStepStatus) -> &'static str {
    match status {
        meow_events::PlanStepStatus::Pending => "pending",
        meow_events::PlanStepStatus::InProgress => "in_progress",
        meow_events::PlanStepStatus::Completed => "completed",
        meow_events::PlanStepStatus::Cancelled => "cancelled",
    }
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
    let normalized = if normalized.is_empty() {
        vec![serde_json::json!({
            "question": "请补充说明你的需求",
            "options": [],
        })]
    } else {
        normalized
    };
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

fn unsupported_background_receipt() -> TaskResult {
    let message =
        "Background subagents are not available in this runtime yet; run this one in the foreground."
            .to_owned();
    TaskResult {
        output: message.clone(),
        ok: false,
        status: SubagentStatus::Failed,
        error: Some(message),
        usage: None,
    }
}

/// `finalAssistantReport` + `usageTotals`：最后一条有正文的 assistant 消息，按 round 汇总 usage。
fn child_report_and_usage(store: &SessionStore) -> (String, Option<UsageSummary>) {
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
struct SubagentHost<'a> {
    inner: &'a mut dyn TurnHost,
    meta: AgentEventMeta,
    task_config: Option<TaskConfig>,
    /// 宿主观测：子 Agent 的文件改动与 run_command 起止对（门禁证据的唯一来源）。
    observations: std::rc::Rc<std::cell::RefCell<governance::ChildObservations>>,
}

impl TurnHost for SubagentHost<'_> {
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
    }

    fn client(&self) -> Client {
        self.inner.client()
    }

    fn approve(
        &mut self,
        request: &crate::approval::ApprovalRequest,
    ) -> crate::approval::ApprovalDecision {
        self.inner.approve(request)
    }

    fn task_config(&self) -> Option<TaskConfig> {
        self.task_config.clone()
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
    plan: &TurnPlan,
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
            plan.provider
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
    );
    object.set(
        "model",
        meow_session::json::JsValue::from(
            plan.provider
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
    );
    meow_session::json::JsValue::Object(object)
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
}

#[derive(Default, Clone)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl FrameCollector {
    fn new(session_id: &str, protocol: Protocol, round_id: &str, turn_id: &str) -> Self {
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
}
