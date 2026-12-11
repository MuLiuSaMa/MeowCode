//! 线上层：按**真实 emit 点**（不是 `types.ts` 的声明顺序）建模的事件形状。
//!
//! 为什么在 `variants.rs`（声明层）之外再建一层：
//! - `types.ts` 的联合只约束「有哪些字段」；字段的书写顺序在 TS 里没有运行时意义，
//!   真正决定线上字节的是 emit 点的对象字面量顺序，以及 `{ ...event, ... }` 展开时
//!   追加键落到的位置；
//! - 广播层（`src/server/server.ts`）还会在尾部追加 `traceId` / `seq`，侧边会话再追加
//!   `side`，并且存在两个**联合之外**的事件（`plugins_changed` / `workspace_changed`）；
//! - 这些差异如果只写在注释里，任何一次「按类型声明把字段捋顺」的重构都会静默改变
//!   线上字节。所以这里把 emit 点的键序固化成类型，契约用例逐字节比对
//!   （fixtures 见 `meowcode-rs/fixtures/events-wire/expected.json`）。
//!
//! 四个已知错序事件（`types.ts` 声明 → 线上）：
//! - `approval_required` → [`WireApprovalRequired`]：`callId` 在 `sessionId` 前，
//!   且多出联合里没有的 `workspace`；
//! - `usage` → [`WireUsage`]：`source` 在 `model` 前；
//! - `turn_complete` → [`WireTurnComplete`]：`durationMs`/`endedAt`/`turnUsage` 在
//!   `files`/`checkpointId`/`canRewind` 前；
//! - `tool_call_progress` → [`WireToolCallProgress`]：`chars` 在 `path` 后。
//!
//! 这一层与声明层之间可以互转（[`TryFrom`]），转化不改变线上字节：声明结构体的
//! 字段顺序已经被上一批适配成了 emit 序，这里显式固定下来，防止以后又「按声明捋顺」。

use std::fmt;

use serde::de::Error as _;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::number::JsNumber;
use crate::types::{
    ApprovalKind, CacheState, CommandRisk, SandboxEscape, TurnFileChangeStat, TurnStatus,
    TurnUsageTotals, UsageSource,
};
use crate::value::JsValue;
use crate::variants::{ApprovalRequired, ToolCallProgress, TurnComplete, Usage};
use crate::wire::{META_KEYS, VariantFields};
use crate::{AgentEventMeta, EventPayload, MeowEvent};

/// `approval_required` 的线上形状。
///
/// 来源（逐字抄自 emit 点的对象字面量）：
/// - `src/agent/runtime.ts:1714` —— `this.emit({ type: "approval_required", ...details })`，
///   即键序完全由 `details`（`PendingApproval`）的字面量决定；
/// - `src/agent/runtime.ts:1768`（`awaitApproval`）：`callId, sessionId, workspace, tool,
///   input, [diff], [risk], [stale], [hookReason]`；
/// - `src/agent/runtime.ts:1810`（`awaitApprovalWithPermissionHooks`）：同上，不含 `stale`；
/// - `src/agent/runtime.ts:1892`（`awaitSandboxEscape`）：`callId, sessionId, workspace,
///   tool, input, sandboxEscape`；
/// - `src/agent/runtime.ts:1952`（`requestHookCommandApproval`）：`callId, sessionId, tool,
///   input, kind, command, hookEvent, [matcher], [source]` —— **没有 `workspace`**。
///
/// 与 `types.ts:146` 的声明差异：声明里 `sessionId` 在 `callId` 前、且没有 `workspace`；
/// 线上 `callId` 在前。父子会话来源三个键（`agentId` / `parentSessionId` /
/// `agentDescription`）不在任何 emit 字面量里，而是子 Agent 事件转发时由
/// `runtime.ts:6319` 的 `{ ...event, agentId, parentSessionId, agentDescription }` 追加在末尾。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireApprovalRequired {
    pub call_id: String,
    pub session_id: String,
    /// `requestHookCommandApproval` 不带这个键：所以它必须是可选、且排在 `tool` 之前，
    /// 缺省时才能落到「工具审批有、hook 审批没有」两种线上形状。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub tool: String,
    pub input: JsValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<CommandRisk>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ApprovalKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_escape: Option<SandboxEscape>,
}

/// `usage` 的线上形状。
///
/// 三个 emit 点：
/// - `src/agent/runtime.ts:1010`（流中实时样本）：
///   `{ type, sessionId, roundId, source, ...usage }` —— `...usage` 是 `TokenUsage`
///   （`types.ts:700`），键序 `inputTokens, uncachedInputTokens, outputTokens,
///   cacheReadTokens, cacheWriteTokens`；**没有 `model`**；
/// - `src/agent/runtime.ts:1017`（撤回）：`{ type, sessionId, roundId, retracted }`；
/// - `src/agent/runtime.ts:5102` / `:5266`（最终真值）：显式
///   `sessionId, roundId, final, source, model, inputTokens, outputTokens,
///   [cacheReadTokens], [cacheWriteTokens], [cacheState], [cacheReason]`。
///
/// 与 `types.ts:212` 的声明差异：声明把 `model` 写在 `source` 前，线上 `source` 在前；
/// 另外 `uncachedInputTokens` 只存在于 `TokenUsage`，联合里没有声明它。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireUsage {
    pub session_id: String,
    pub round_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#final: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retracted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<UsageSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<JsNumber>,
    /// `TokenUsage.uncachedInputTokens`：`...usage` 展开时夹在 input/output 之间。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncached_input_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_state: Option<CacheState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_reason: Option<String>,
}

/// `turn_complete` 的线上形状。
///
/// 来源：`src/agent/runtime.ts:4018` 的 emit 字面量：`sessionId, status, turnId,
/// durationMs, endedAt, [turnUsage], [files], [checkpointId], [canRewind]`；
/// `turnUsage` 只在有任意累计 token 时展开，`files` 只在有文件改动时展开，
/// `checkpointId` / `canRewind` 只在拿到检查点时成对展开。
///
/// 与 `types.ts:240` 的声明差异：声明把 `files`/`checkpointId`/`canRewind` 写在
/// `durationMs`/`endedAt`/`turnUsage` 之前，线上整段后移。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireTurnComplete {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TurnStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_usage: Option<TurnUsageTotals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<TurnFileChangeStat>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_rewind: Option<bool>,
}

/// `tool_call_progress` 的线上形状。
///
/// 来源：`src/agent/runtime.ts:4958` 的 emit 字面量：`sessionId, count, [tool],
/// [names], [path], chars`。`chars` 取自 `progress.chars`，**恒定出现**，且排在 `path`
/// 之后（emit 里它是最后一个键）。
///
/// 与 `types.ts:321` 的声明差异：声明是 `count, tool, names, chars, path`，
/// 线上 `chars` 被挪到最后。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireToolCallProgress {
    pub session_id: String,
    pub count: JsNumber,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// emit 里无条件携带（不是可选字段），所以线上每一帧都有它。
    pub chars: JsNumber,
}

/// `plugins_changed`：**联合之外**的广播事件，只有 `type`。
///
/// 来源：`src/server/server.ts:814` / `:876` 的 `broadcast({ type: "plugins_changed" })`。
/// 它不经过 runtime 的 `onEvent`，因此没有 `traceId`，只在 `broadcast` 里拿到 `seq`
/// （`server.ts:887`）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WirePluginsChanged {}

/// `workspace_changed`：**联合之外**的广播事件。
///
/// 来源：`src/server/server.ts:963` 的
/// `broadcast({ type: "workspace_changed", ...(sessionId ? { sessionId } : {}),
/// root, paths, ...(degraded ? { degraded: true } : {}) })`。
/// 同样不经过 runtime 的 `onEvent`，只有 `seq`、没有 `traceId`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireWorkspaceChanged {
    /// 监听器绑定时的当前会话；没有会话时整个键不出现。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub root: String,
    /// 去抖合并后的相对路径，最多 200 条；纯 `.git` 变动时可以是空数组。
    pub paths: Vec<String>,
    /// 监听不可用（网络盘等）时才出现，且恒为 `true`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<bool>,
}

/// 已建模线上形状的事件载荷（不含 `type` 与 meta）。
///
/// 和 [`crate::EventPayload`] 一样：事件是「构造 → 序列化 → 丢弃」的短命对象，
/// 最大的变体（审批）带几个可选字符串，Box 只会多一次分配，所以整枚举直接放行。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum WirePayload {
    ApprovalRequired(WireApprovalRequired),
    Usage(WireUsage),
    TurnComplete(WireTurnComplete),
    ToolCallProgress(WireToolCallProgress),
    PluginsChanged(WirePluginsChanged),
    WorkspaceChanged(WireWorkspaceChanged),
}

impl WirePayload {
    /// 全部线上变体的 `type` 值。
    pub const TAGS: &'static [&'static str] = &[
        "approval_required",
        "usage",
        "turn_complete",
        "tool_call_progress",
        "plugins_changed",
        "workspace_changed",
    ];

    /// 变体的 `type` 值。
    pub fn tag(&self) -> &'static str {
        match self {
            Self::ApprovalRequired(_) => "approval_required",
            Self::Usage(_) => "usage",
            Self::TurnComplete(_) => "turn_complete",
            Self::ToolCallProgress(_) => "tool_call_progress",
            Self::PluginsChanged(_) => "plugins_changed",
            Self::WorkspaceChanged(_) => "workspace_changed",
        }
    }

    /// 是否只存在于广播层（联合之外）。
    pub fn is_broadcast_only(&self) -> bool {
        matches!(self, Self::PluginsChanged(_) | Self::WorkspaceChanged(_))
    }

    fn from_tagged(tag: &str, value: Value) -> Result<Self, serde_json::Error> {
        match tag {
            "approval_required" => serde_json::from_value(value).map(Self::ApprovalRequired),
            "usage" => serde_json::from_value(value).map(Self::Usage),
            "turn_complete" => serde_json::from_value(value).map(Self::TurnComplete),
            "tool_call_progress" => serde_json::from_value(value).map(Self::ToolCallProgress),
            "plugins_changed" => serde_json::from_value(value).map(Self::PluginsChanged),
            "workspace_changed" => serde_json::from_value(value).map(Self::WorkspaceChanged),
            other => Err(serde::de::Error::custom(format!(
                "未知的线上事件 type: {other}"
            ))),
        }
    }
}

impl Serialize for WirePayload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::ApprovalRequired(inner) => inner.serialize(serializer),
            Self::Usage(inner) => inner.serialize(serializer),
            Self::TurnComplete(inner) => inner.serialize(serializer),
            Self::ToolCallProgress(inner) => inner.serialize(serializer),
            Self::PluginsChanged(inner) => inner.serialize(serializer),
            Self::WorkspaceChanged(inner) => inner.serialize(serializer),
        }
    }
}

/// 一条线上事件：emit 点载荷 + 子 Agent 转发时追加的来源信息。
#[derive(Debug, Clone, PartialEq)]
pub struct WireEvent {
    pub payload: WirePayload,
    pub meta: AgentEventMeta,
}

impl WireEvent {
    pub fn new(payload: WirePayload) -> Self {
        Self {
            payload,
            meta: AgentEventMeta::default(),
        }
    }

    pub fn with_meta(payload: WirePayload, meta: AgentEventMeta) -> Self {
        Self { payload, meta }
    }

    pub fn tag(&self) -> &'static str {
        self.payload.tag()
    }

    /// `JSON.stringify(event)` 的等价文本。
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).expect("WireEvent 序列化不应失败")
    }

    /// `JSON.stringify({ ...event, seq })` 的等价文本（`server.ts:887`）。
    pub fn to_json_string_with_seq(&self, seq: u64) -> String {
        serde_json::to_string(&WireWithSeq::new(self, seq)).expect("WireEvent 序列化不应失败")
    }

    /// `JSON.stringify({ ...event, traceId, seq })` 的等价文本。
    ///
    /// 广播链路：`server.ts:938` 先追加 `traceId`（`instance.getTraceId()`，可能是
    /// `null`），`broadcast` 再追加 `seq`。
    pub fn to_json_string_with_frame(&self, trace_id: Option<&str>, seq: u64) -> String {
        serde_json::to_string(&WireWithFrame::new(self, trace_id, seq))
            .expect("WireEvent 序列化不应失败")
    }

    /// `JSON.stringify({ ...event, side: true, traceId, seq })` 的等价文本（侧边会话）。
    ///
    /// 来源：`server.ts:1214`——`side` 在 `traceId` **之前**追加，所以键序是
    /// `side, traceId, seq`，不是 `traceId, side`。
    pub fn to_json_string_with_side_frame(&self, trace_id: Option<&str>, seq: u64) -> String {
        serde_json::to_string(&WireWithSideFrame::new(self, trace_id, seq))
            .expect("WireEvent 序列化不应失败")
    }

    /// 从线上 JSON 文本还原（meta 键会被摘出来放回 [`WireEvent::meta`]）。
    pub fn from_json_str(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}

/// 线上帧的尾部：广播层逐层追加快照。
#[derive(Debug, Clone, Copy)]
enum Tail<'a> {
    /// 事件本体：`JSON.stringify(event)`
    Body,
    /// `{ ...event, seq }`（`server.ts:887`）
    Seq(u64),
    /// `{ ...event, traceId, seq }`（`server.ts:938` → `:887`）
    Frame { trace_id: Option<&'a str>, seq: u64 },
    /// `{ ...event, side, traceId, seq }`（`server.ts:1214` → `:887`）
    SideFrame { trace_id: Option<&'a str>, seq: u64 },
}

fn serialize_with_tail<S: Serializer>(
    event: &WireEvent,
    serializer: S,
    tail: Tail<'_>,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("type", event.payload.tag())?;
    // 线上变体都不声明 meta 键，转发时三个键只会按 META_KEYS 的顺序追加到末尾；
    // 复用声明层的合并实现，避免两处展开语义分叉。
    let mut fields = VariantFields::new(&mut map, &event.meta);
    event.payload.serialize(&mut fields)?;
    fields.finish()?;
    match tail {
        Tail::Body => {}
        Tail::Seq(seq) => {
            map.serialize_entry("seq", &JsNumber::from(seq))?;
        }
        Tail::Frame { trace_id, seq } => {
            map.serialize_entry("traceId", &trace_id)?;
            map.serialize_entry("seq", &JsNumber::from(seq))?;
        }
        Tail::SideFrame { trace_id, seq } => {
            map.serialize_entry("side", &true)?;
            map.serialize_entry("traceId", &trace_id)?;
            map.serialize_entry("seq", &JsNumber::from(seq))?;
        }
    }
    map.end()
}

impl Serialize for WireEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_with_tail(self, serializer, Tail::Body)
    }
}

/// `JSON.stringify({ ...event, seq })`。
#[derive(Debug, Clone, Copy)]
pub struct WireWithSeq<'a> {
    event: &'a WireEvent,
    seq: u64,
}

impl<'a> WireWithSeq<'a> {
    pub fn new(event: &'a WireEvent, seq: u64) -> Self {
        Self { event, seq }
    }
}

impl Serialize for WireWithSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_with_tail(self.event, serializer, Tail::Seq(self.seq))
    }
}

/// `JSON.stringify({ ...event, traceId, seq })`。
#[derive(Debug, Clone, Copy)]
pub struct WireWithFrame<'a> {
    event: &'a WireEvent,
    trace_id: Option<&'a str>,
    seq: u64,
}

impl<'a> WireWithFrame<'a> {
    pub fn new(event: &'a WireEvent, trace_id: Option<&'a str>, seq: u64) -> Self {
        Self {
            event,
            trace_id,
            seq,
        }
    }
}

impl Serialize for WireWithFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_with_tail(
            self.event,
            serializer,
            Tail::Frame {
                trace_id: self.trace_id,
                seq: self.seq,
            },
        )
    }
}

/// `JSON.stringify({ ...event, side: true, traceId, seq })`。
#[derive(Debug, Clone, Copy)]
pub struct WireWithSideFrame<'a> {
    event: &'a WireEvent,
    trace_id: Option<&'a str>,
    seq: u64,
}

impl<'a> WireWithSideFrame<'a> {
    pub fn new(event: &'a WireEvent, trace_id: Option<&'a str>, seq: u64) -> Self {
        Self {
            event,
            trace_id,
            seq,
        }
    }
}

impl Serialize for WireWithSideFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_with_tail(
            self.event,
            serializer,
            Tail::SideFrame {
                trace_id: self.trace_id,
                seq: self.seq,
            },
        )
    }
}

impl<'de> Deserialize<'de> for WireEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| D::Error::custom("线上事件必须是 JSON 对象"))?;
        // preserve_order 下 `Map::remove` 是 swap_remove，会把末尾键挪过来；必须 shift_remove
        let tag = object
            .shift_remove("type")
            .and_then(|tag| tag.as_str().map(str::to_owned))
            .ok_or_else(|| D::Error::custom("线上事件缺少 type 字段"))?;

        // 线上变体都不声明 meta 键：出现即视为转发时追加的来源信息，摘出来单独保存，
        // 否则会变成 payload 的未知字段。
        let mut meta = AgentEventMeta::default();
        for (index, key) in META_KEYS.iter().enumerate() {
            let Some(raw) = object.shift_remove(*key) else {
                continue;
            };
            let text = raw
                .as_str()
                .ok_or_else(|| D::Error::custom(format!("{key} 必须是字符串")))?;
            meta.set(index, text.to_owned());
        }

        let payload = WirePayload::from_tagged(&tag, value).map_err(D::Error::custom)?;
        Ok(Self { payload, meta })
    }
}

// ───────────────────────── 与声明层的互转 ─────────────────────────

/// 声明变体与线上变体互转失败的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireConversionError {
    /// 这个 `type` 还没有建模线上形状（联合里有 40 个变体属于这种情况）。
    NoWireShape { tag: &'static str },
    /// 这个 `type` 只存在于广播层，`types.ts` 的联合里没有对应变体。
    NoDeclaredVariant { tag: &'static str },
}

impl fmt::Display for WireConversionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoWireShape { tag } => write!(formatter, "{tag} 尚未建模线上形状"),
            Self::NoDeclaredVariant { tag } => {
                write!(formatter, "{tag} 只存在于广播层，联合里没有对应变体")
            }
        }
    }
}

impl std::error::Error for WireConversionError {}

impl From<ApprovalRequired> for WireApprovalRequired {
    fn from(details: ApprovalRequired) -> Self {
        Self {
            call_id: details.call_id,
            session_id: details.session_id,
            workspace: details.workspace,
            tool: details.tool,
            input: details.input,
            diff: details.diff,
            risk: details.risk,
            stale: details.stale,
            kind: details.kind,
            command: details.command,
            hook_event: details.hook_event,
            matcher: details.matcher,
            source: details.source,
            hook_reason: details.hook_reason,
            sandbox_escape: details.sandbox_escape,
        }
    }
}

impl From<WireApprovalRequired> for ApprovalRequired {
    fn from(details: WireApprovalRequired) -> Self {
        Self {
            call_id: details.call_id,
            session_id: details.session_id,
            workspace: details.workspace,
            // 线上形状里这三个键是 meta 追加的，不属于 emit 字面量
            parent_session_id: None,
            agent_id: None,
            agent_description: None,
            tool: details.tool,
            input: details.input,
            diff: details.diff,
            risk: details.risk,
            stale: details.stale,
            kind: details.kind,
            command: details.command,
            hook_event: details.hook_event,
            matcher: details.matcher,
            source: details.source,
            hook_reason: details.hook_reason,
            sandbox_escape: details.sandbox_escape,
        }
    }
}

impl From<Usage> for WireUsage {
    fn from(usage: Usage) -> Self {
        Self {
            session_id: usage.session_id,
            round_id: usage.round_id,
            r#final: usage.r#final,
            retracted: usage.retracted,
            source: usage.source,
            model: usage.model,
            input_tokens: usage.input_tokens,
            uncached_input_tokens: usage.uncached_input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cache_state: usage.cache_state,
            cache_reason: usage.cache_reason,
        }
    }
}

impl From<WireUsage> for Usage {
    fn from(usage: WireUsage) -> Self {
        Self {
            session_id: usage.session_id,
            round_id: usage.round_id,
            r#final: usage.r#final,
            retracted: usage.retracted,
            source: usage.source,
            model: usage.model,
            input_tokens: usage.input_tokens,
            uncached_input_tokens: usage.uncached_input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cache_state: usage.cache_state,
            cache_reason: usage.cache_reason,
        }
    }
}

impl From<TurnComplete> for WireTurnComplete {
    fn from(turn: TurnComplete) -> Self {
        Self {
            session_id: turn.session_id,
            status: turn.status,
            turn_id: turn.turn_id,
            duration_ms: turn.duration_ms,
            ended_at: turn.ended_at,
            turn_usage: turn.turn_usage,
            files: turn.files,
            checkpoint_id: turn.checkpoint_id,
            can_rewind: turn.can_rewind,
        }
    }
}

impl From<WireTurnComplete> for TurnComplete {
    fn from(turn: WireTurnComplete) -> Self {
        Self {
            session_id: turn.session_id,
            status: turn.status,
            turn_id: turn.turn_id,
            duration_ms: turn.duration_ms,
            ended_at: turn.ended_at,
            turn_usage: turn.turn_usage,
            files: turn.files,
            checkpoint_id: turn.checkpoint_id,
            can_rewind: turn.can_rewind,
        }
    }
}

impl From<ToolCallProgress> for WireToolCallProgress {
    fn from(progress: ToolCallProgress) -> Self {
        Self {
            session_id: progress.session_id,
            count: progress.count,
            tool: progress.tool,
            names: progress.names,
            path: progress.path,
            // 真实 emit 点总是带 `progress.chars`；声明里它是可选项，缺省时这里只能补 0
            // （线上不会出现「没有 chars」的 tool_call_progress，见类型注释）
            chars: progress.chars.unwrap_or_default(),
        }
    }
}

impl From<WireToolCallProgress> for ToolCallProgress {
    fn from(progress: WireToolCallProgress) -> Self {
        Self {
            session_id: progress.session_id,
            count: progress.count,
            tool: progress.tool,
            names: progress.names,
            path: progress.path,
            chars: Some(progress.chars),
        }
    }
}

/// 把声明变体里内联携带的 meta 键搬进 [`AgentEventMeta`]（只填空槽）。
fn absorb_meta(meta: &mut AgentEventMeta, details: &ApprovalRequired) {
    if meta.agent_id.is_none() {
        meta.agent_id = details.agent_id.clone();
    }
    if meta.parent_session_id.is_none() {
        meta.parent_session_id = details.parent_session_id.clone();
    }
    if meta.agent_description.is_none() {
        meta.agent_description = details.agent_description.clone();
    }
}

impl TryFrom<MeowEvent> for WireEvent {
    type Error = WireConversionError;

    fn try_from(event: MeowEvent) -> Result<Self, Self::Error> {
        let MeowEvent { payload, mut meta } = event;
        let payload = match payload {
            EventPayload::ApprovalRequired(details) => {
                // 声明结构体把来源字段建成了普通字段：转线上时它们属于 meta，
                // 否则会被当成 emit 字面量的一部分（位置也错）。
                absorb_meta(&mut meta, &details);
                WirePayload::ApprovalRequired(details.into())
            }
            EventPayload::Usage(usage) => WirePayload::Usage(usage.into()),
            EventPayload::TurnComplete(turn) => WirePayload::TurnComplete(turn.into()),
            EventPayload::ToolCallProgress(progress) => {
                WirePayload::ToolCallProgress(progress.into())
            }
            other => {
                return Err(WireConversionError::NoWireShape { tag: other.tag() });
            }
        };
        Ok(Self { payload, meta })
    }
}

impl TryFrom<WireEvent> for MeowEvent {
    type Error = WireConversionError;

    fn try_from(event: WireEvent) -> Result<Self, Self::Error> {
        let WireEvent { payload, meta } = event;
        let tag = payload.tag();
        let payload = match payload {
            WirePayload::ApprovalRequired(details) => {
                EventPayload::ApprovalRequired(details.into())
            }
            WirePayload::Usage(usage) => EventPayload::Usage(usage.into()),
            WirePayload::TurnComplete(turn) => EventPayload::TurnComplete(turn.into()),
            WirePayload::ToolCallProgress(progress) => {
                EventPayload::ToolCallProgress(progress.into())
            }
            WirePayload::PluginsChanged(_) | WirePayload::WorkspaceChanged(_) => {
                return Err(WireConversionError::NoDeclaredVariant { tag });
            }
        };
        Ok(Self { payload, meta })
    }
}
