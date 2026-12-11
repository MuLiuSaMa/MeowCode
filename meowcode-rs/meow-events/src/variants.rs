//! `MeowEvent` 的 44 个变体（对齐 `src/agent/types.ts` 的联合）。
//!
//! 每个变体一个结构体，字段顺序 = TS 声明顺序（`type` 由 [`crate::MeowEvent`] 统一写在最前）。
//! 联合本身在 TS 里是 `AgentEventMeta & (...)`，但那只是类型层面的交叉；
//! 线上键序由 runtime 的 `{ ...event, agentId, parentSessionId, agentDescription }` 决定，
//! 见 [`crate::wire`]。

use serde::{Deserialize, Serialize, Serializer};

use crate::number::JsNumber;
use crate::types::*;
use crate::value::JsValue;

/// 服务端握手。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConnected {
    pub version: String,
}

/// 工作区 git 状态变化（2s 节流）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitChanged {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// 回合开始。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageStart {
    pub session_id: String,
    /// 由排队消息启动的回合：对应排队项 id
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_id: Option<String>,
    /// 本回合的用户消息文本
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// 模型思考内容的流式增量。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingDelta {
    pub session_id: String,
    pub delta: String,
}

/// 正文流式增量。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantDelta {
    pub session_id: String,
    pub delta: String,
    /// 思考刚结束、首个正文增量时携带一次
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_ms: Option<JsNumber>,
}

/// 正文结束。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageComplete {
    pub session_id: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_ms: Option<JsNumber>,
}

/// 思考结束。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingComplete {
    pub session_id: String,
    pub thinking_ms: JsNumber,
}

/// 工具开始执行。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStarted {
    pub session_id: String,
    pub call_id: String,
    pub tool: String,
    pub input: JsValue,
}

/// 工具输出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutput {
    pub session_id: String,
    pub call_id: String,
    pub output: String,
    pub truncated: bool,
    /// 完整内容已落盘时的相对路径
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spilled: Option<String>,
    /// 工具返回的图片（截图类）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<ToolImage>>,
    /// 工具返回的视频引用（show_video）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub videos: Option<Vec<ToolVideoRef>>,
}

/// 工具执行结束。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolFinished {
    pub session_id: String,
    pub call_id: String,
    pub ok: bool,
}

/// 回合开始的可回滚点已落盘。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointCreated {
    pub session_id: String,
    pub checkpoint_id: String,
    pub turn_id: String,
    pub has_snapshot: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// 仅回滚代码（mode="code"）完成。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesRewound {
    pub session_id: String,
    pub checkpoint_id: String,
    pub restored: JsNumber,
    pub deleted: JsNumber,
}

/// 需要用户审批。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequired {
    /// `PendingApproval.callId` 是 emit 点的第一个键（`{ type, ...details }`）
    pub call_id: String,
    pub session_id: String,
    /// 发起审批的工作区（子 Agent 的审批记在父会话上）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 子 Agent 审批时指向发起它的父会话
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_description: Option<String>,
    pub tool: String,
    pub input: JsValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// 明显危险的命令特征
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<CommandRisk>,
    /// 审批期间文件被改动，预览已重新生成
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    /// tool = 工具审批；hook = 每次询问模式下 hook 命令运行审批
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ApprovalKind>,
    /// hook 命令审批的展示字段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// PreToolUse hook 要求人工确认的原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_reason: Option<String>,
    /// 沙箱拒绝后的「沙箱外重试」审批
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_escape: Option<SandboxEscape>,
}

/// 审批已结算。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalResolved {
    pub session_id: String,
    pub call_id: String,
    pub approved: bool,
    /// user = 用户点选；hook = PermissionRequest 自动应答；abort = 回合中止
    pub by: ApprovalBy,
    /// 用户拒绝时填写的理由
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

/// 回合出错。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEvent {
    pub session_id: String,
    pub message: String,
}

/// 流式请求断线后的自动重连。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reconnect {
    pub session_id: String,
    pub phase: ReconnectPhase,
    pub attempt: JsNumber,
    pub max_attempts: JsNumber,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 自我学习进度。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LearningProgress {
    pub session_id: String,
    pub run_id: String,
    pub trigger: LearningTrigger,
    pub phase: LearningPhase,
    pub step: JsNumber,
    pub total: JsNumber,
    pub status: LearningStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// ask_user 虚拟工具：模型提出澄清问题。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUser {
    pub session_id: String,
    pub call_id: String,
    pub questions: Vec<AskUserQuestion>,
}

/// 一次模型调用的用量样本。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub session_id: String,
    /// 本次模型调用的稳定 id
    pub round_id: String,
    /// true = 该轮的最终真值；缺省 = 流中实时样本
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#final: Option<bool>,
    /// 该轮被放弃（重试/中止）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retracted: Option<bool>,
    /// 调用来源；缺省 = 主对话
    ///
    /// emit 点（`{ type, sessionId, roundId, source, ...usage }`）把 `source` 放在 `model`
    /// 之前，与 types.ts 的声明顺序相反。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<UsageSource>,
    /// 实际应答的模型名
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<JsNumber>,
    /// 既没命中缓存也没写入缓存的那部分输入（实时样本来自 `TokenUsage` 的展开）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncached_input_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<JsNumber>,
    /// 前缀缓存诊断状态
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_state: Option<CacheState>,
    /// 状态变化原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_reason: Option<String>,
}

/// 回合收尾。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnComplete {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TurnStatus>,
    /// 回合 id：前端插入编辑汇总卡片时按它去重
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// 本回合总耗时（毫秒，墙钟）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<JsNumber>,
    /// 本回合结束时间（ISO）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    /// 本回合主对话消耗的 Token 汇总
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_usage: Option<TurnUsageTotals>,
    /// 本轮改过的文件（按路径聚合）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<TurnFileChangeStat>>,
    /// 本轮开始时的自动检查点
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    /// 该检查点是否带文件快照
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_rewind: Option<bool>,
}

/// 供应商故障转移。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSwitched {
    pub session_id: String,
    pub from: String,
    pub to: String,
    pub reason: String,
}

/// 计划更新。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanUpdated {
    pub session_id: String,
    pub steps: Vec<PlanStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}

/// 会话模式切换。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModeEvent {
    pub session_id: String,
    pub mode: SessionMode,
}

/// 主 Agent 档位切换。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileEvent {
    pub session_id: String,
    pub profile: AgentProfileId,
}

/// 计划模式下计划文档写入完成。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanDocumented {
    pub session_id: String,
    pub path: String,
}

/// 上下文溢出，开始压缩历史。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionStarted {
    pub session_id: String,
}

/// 压缩完成。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionCompleted {
    pub session_id: String,
    pub summary: String,
}

/// 压缩失败。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionFailed {
    pub session_id: String,
    pub message: String,
}

/// 压缩质量观测结算。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionQuality {
    pub session_id: String,
    pub compaction_id: String,
    pub baseline_count: JsNumber,
    pub reread_paths: Vec<String>,
    pub window_turns: JsNumber,
}

/// 后台预热压缩。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionWarmup {
    pub session_id: String,
    pub phase: CompactionWarmupPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 会话标题已生成 / 已更新。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTitle {
    pub session_id: String,
    pub title: String,
}

/// 文件被 Agent 修改（审阅面板数据源）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChanged {
    pub session_id: String,
    /// 触发这次改动的工具调用 id
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub path: String,
    pub operation: FileOperation,
    /// 本次改动的增删行数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<JsNumber>,
}

/// 模型正在流式生成工具调用参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallProgress {
    pub session_id: String,
    /// 已出现的工具调用数量
    pub count: JsNumber,
    /// 最近一个工具的名字
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// 当前所有工具调用的名字
    #[serde(skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
    /// 已经能完整读出的目标文件路径
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 已生成的参数字符数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chars: Option<JsNumber>,
}

/// 子 Agent 已启动；sessionId 为父会话。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentStarted {
    pub session_id: String,
    pub parent_session_id: String,
    pub agent_id: String,
    pub call_id: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<AgentRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    /// 子 Agent 的完整任务提示
    pub prompt: String,
    pub started_at: String,
}

/// 已完成的子 Agent 被用户继续对话。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentResumed {
    pub session_id: String,
    pub parent_session_id: String,
    pub agent_id: String,
    pub call_id: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<AgentRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    pub prompt: String,
    pub started_at: String,
}

/// 子 Agent 已结束；sessionId 为父会话。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentCompleted {
    pub session_id: String,
    pub parent_session_id: String,
    pub agent_id: String,
    pub call_id: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<AgentRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    pub status: SubagentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 最终报告（已截断）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    pub ended_at: String,
    pub duration_ms: JsNumber,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageSummary>,
}

/// 后台任务结束。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobExited {
    pub session_id: String,
    pub job_id: String,
    pub command: String,
    /// `number | null`：恒定出现，被信号杀掉时为 null（不能用 skip_serializing_if）
    pub code: Option<JsNumber>,
    /// 退出时的尾部输出（已截断）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
}

/// 子 Agent 运行中用户插话：已入队。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSteerQueued {
    pub session_id: String,
    pub steer_id: String,
    pub text: String,
}

/// 插话已注入子 Agent 上下文并落盘。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSteerDelivered {
    pub session_id: String,
    pub steer_id: String,
    pub text: String,
}

/// 子 Agent 在插话生效前结束/被停止。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSteerDropped {
    pub session_id: String,
    pub steer_id: String,
    pub text: String,
    pub reason: SteerDropReason,
}

/// 治理 run 已准入。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowAdmitted {
    pub session_id: String,
    pub tier: WorkflowTier,
    pub task_shape: String,
    pub lanes: Vec<WorkflowAdmittedLane>,
}

/// 治理 gate 判定落账。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowGate {
    pub session_id: String,
    pub lane_id: String,
    pub gate: String,
    pub verdict: GateVerdict,
    /// 关 gate 的 agent（root 表示根侧自证）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub message: String,
}

/// 治理 roadmap 快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRoadmap {
    pub session_id: String,
    pub tier: WorkflowTier,
    pub completed: bool,
    pub lanes: Vec<WorkflowRoadmapLane>,
}

/// 契约角色的宿主校验结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildResult {
    pub session_id: String,
    pub agent_id: String,
    pub call_id: String,
    pub role: AgentRole,
    pub result: ChildResultPayload,
}

macro_rules! event_payload {
    ($($variant:ident($inner:ty) => $tag:literal),* $(,)?) => {
        /// `MeowEvent` 的变体载荷（不含 meta）。
        ///
        /// 事件是「构造 → 序列化 → 丢弃」的短命对象；最大的变体（`approval_required`）
        /// 带几个可选字符串，Box 反而多一次分配，所以整枚举直接放行。
        #[allow(clippy::large_enum_variant)]
        #[derive(Debug, Clone, PartialEq)]
        pub enum EventPayload {
            $($variant($inner),)*
        }

        impl EventPayload {
            /// 全部变体的 `type` 值，顺序 = `types.ts` 的声明顺序。
            pub const TAGS: &'static [&'static str] = &[$($tag),*];

            /// 变体的 `type` 值。
            pub fn tag(&self) -> &'static str {
                match self {
                    $(EventPayload::$variant(_) => $tag,)*
                }
            }

            /// 按 `type` 反序列化出变体；未知 `type` 直接报错（不猜）。
            pub(crate) fn from_tagged(
                tag: &str,
                value: serde_json::Value,
            ) -> Result<Self, serde_json::Error> {
                match tag {
                    $($tag => serde_json::from_value(value).map(EventPayload::$variant),)*
                    other => Err(serde::de::Error::custom(format!(
                        "未知的 MeowEvent type: {other}"
                    ))),
                }
            }
        }

        // 只转发给变体结构体：键序由结构体的字段声明顺序决定，`type` 与 meta 由 wire 负责。
        impl Serialize for EventPayload {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    $(EventPayload::$variant(inner) => inner.serialize(serializer),)*
                }
            }
        }
    };
}

event_payload! {
    ServerConnected(ServerConnected) => "server.connected",
    GitChanged(GitChanged) => "git_changed",
    MessageStart(MessageStart) => "message_start",
    ThinkingDelta(ThinkingDelta) => "thinking_delta",
    AssistantDelta(AssistantDelta) => "assistant_delta",
    MessageComplete(MessageComplete) => "message_complete",
    ThinkingComplete(ThinkingComplete) => "thinking_complete",
    ToolStarted(ToolStarted) => "tool_started",
    ToolOutput(ToolOutput) => "tool_output",
    ToolFinished(ToolFinished) => "tool_finished",
    CheckpointCreated(CheckpointCreated) => "checkpoint_created",
    FilesRewound(FilesRewound) => "files_rewound",
    ApprovalRequired(ApprovalRequired) => "approval_required",
    ApprovalResolved(ApprovalResolved) => "approval_resolved",
    ErrorEvent(ErrorEvent) => "error",
    Reconnect(Reconnect) => "reconnect",
    LearningProgress(LearningProgress) => "learning_progress",
    AskUser(AskUser) => "ask_user",
    Usage(Usage) => "usage",
    TurnComplete(TurnComplete) => "turn_complete",
    ProviderSwitched(ProviderSwitched) => "provider_switched",
    PlanUpdated(PlanUpdated) => "plan_updated",
    SessionModeEvent(SessionModeEvent) => "session_mode",
    AgentProfileEvent(AgentProfileEvent) => "agent_profile",
    PlanDocumented(PlanDocumented) => "plan_documented",
    CompactionStarted(CompactionStarted) => "compaction_started",
    CompactionCompleted(CompactionCompleted) => "compaction_completed",
    CompactionFailed(CompactionFailed) => "compaction_failed",
    CompactionQuality(CompactionQuality) => "compaction_quality",
    CompactionWarmup(CompactionWarmup) => "compaction_warmup",
    SessionTitle(SessionTitle) => "session_title",
    FileChanged(FileChanged) => "file_changed",
    ToolCallProgress(ToolCallProgress) => "tool_call_progress",
    SubagentStarted(SubagentStarted) => "subagent_started",
    SubagentResumed(SubagentResumed) => "subagent_resumed",
    SubagentCompleted(SubagentCompleted) => "subagent_completed",
    JobExited(JobExited) => "job_exited",
    SubagentSteerQueued(SubagentSteerQueued) => "subagent_steer_queued",
    SubagentSteerDelivered(SubagentSteerDelivered) => "subagent_steer_delivered",
    SubagentSteerDropped(SubagentSteerDropped) => "subagent_steer_dropped",
    WorkflowAdmitted(WorkflowAdmitted) => "workflow_admitted",
    WorkflowGate(WorkflowGate) => "workflow_gate",
    WorkflowRoadmap(WorkflowRoadmap) => "workflow_roadmap",
    ChildResult(ChildResult) => "child_result",
}

/// 变体清单的一项：名字 + 是否带 `sessionId`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantInfo {
    #[serde(rename = "type")]
    pub tag: &'static str,
    /// 变体是否声明了 `sessionId` 键。
    pub has_session_id: bool,
    /// `sessionId` 是否必填（`git_changed` 声明了但可选）。
    pub session_id_required: bool,
}

/// 全部变体的清单，顺序与 `types.ts` 一致。
pub fn variant_manifest() -> Vec<VariantInfo> {
    EventPayload::TAGS
        .iter()
        .map(|tag| {
            // server.connected 不带 sessionId；git_changed 带但可选；其余一律必填
            let (has_session_id, session_id_required) = match *tag {
                "server.connected" => (false, false),
                "git_changed" => (true, false),
                _ => (true, true),
            };
            VariantInfo {
                tag,
                has_session_id,
                session_id_required,
            }
        })
        .collect()
}

/// 变体自身是否声明了 meta 的三个键（顺序：`agentId` / `parentSessionId` / `agentDescription`）。
///
/// runtime 转发子 Agent 事件时用的是 `{ ...event, agentId, parentSessionId, agentDescription }`：
/// 变体已声明的键**原地覆盖**（位置不变），未声明的键按这个顺序**追加到末尾**。
pub(crate) fn declared_meta_keys(tag: &str) -> [bool; 3] {
    match tag {
        "subagent_started" | "subagent_resumed" | "subagent_completed" => [true, true, false],
        "workflow_gate" | "child_result" => [true, false, false],
        // 审批弹窗的 details 自己声明了三个来源键（子 Agent 的审批记在父会话上）
        "approval_required" => [true, true, true],
        _ => [false, false, false],
    }
}
