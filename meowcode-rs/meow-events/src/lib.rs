//! Agent 事件协议（`MeowEvent`）：类型与线上序列化形状。
//!
//! 唯一事实来源是 Node 端 `src/agent/types.ts` 的 `AgentEventMeta & (...)` 联合。
//! 本 crate 只管「事件本身长什么样、怎么写成 JSON」：
//!
//! - 键序 = 事件对象字面量的顺序（绝大多数与 `types.ts` 的声明顺序一致），`type` 永远在最前；
//! - 可选字段缺省时**不出现**（不是 null）；`job_exited.code` 是 `number | null`，恒定出现；
//! - 数字按 JS 的 `Number::toString` 写法（`1e+21` / `1e-7`），不是 serde_json 默认的 ryu；
//! - meta 按 `runtime.ts` 的 `{ ...event, agentId, parentSessionId, agentDescription }` 合并：
//!   变体已声明的键原地覆盖，新键按该顺序追加在末尾；
//! - `seq` 按 `server.ts` 的 `{ ...event, seq }` 追加在末尾，见 [`MeowEvent::to_json_string_with_seq`]。
//!
//! 声明顺序并不总等于线上顺序：四个事件（`approval_required` / `usage` /
//! `turn_complete` / `tool_call_progress`）的 emit 字面量把字段写成了另一种顺序，
//! 广播层还会追加 `traceId` / `side`，并有两个联合之外的事件。这些「线上层」形状
//! 独立建模在 `wire_shapes`，与声明层可互转（见 [`WireEvent`]、[`WirePayload`]）。
//!
//! SSE 的序号分配 / 重放 / 整流 / 心跳在 `meow-server::events`，这里不碰。

mod number;
mod types;
mod value;
mod variants;
mod wire;
mod wire_shapes;

pub use number::{JsNumber, js_number_text};
pub use types::*;
pub use value::JsValue;
pub use variants::*;
pub use wire::{WithFrame, WithSeq};
pub use wire_shapes::*;

/// 子 Agent 事件由父 runtime 广播时附加的来源信息。
///
/// 合并口径见 [`crate::wire`]：不是「平铺在对象前面」，而是 JS 展开语义 ——
/// 变体声明过的键原地覆盖，没声明的键按字段顺序追加在事件字段之后。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentEventMeta {
    pub agent_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub agent_description: Option<String>,
}

impl AgentEventMeta {
    /// 按 `agentId` / `parentSessionId` / `agentDescription` 的固定下标取值。
    pub(crate) fn get(&self, index: usize) -> Option<&str> {
        match index {
            0 => self.agent_id.as_deref(),
            1 => self.parent_session_id.as_deref(),
            2 => self.agent_description.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn set(&mut self, index: usize, value: String) {
        match index {
            0 => self.agent_id = Some(value),
            1 => self.parent_session_id = Some(value),
            2 => self.agent_description = Some(value),
            _ => {}
        }
    }

    /// 三个键是否全部缺省。
    pub fn is_empty(&self) -> bool {
        self.agent_id.is_none()
            && self.parent_session_id.is_none()
            && self.agent_description.is_none()
    }
}

/// 一条 Agent 事件：变体载荷 + 来源信息。
#[derive(Debug, Clone, PartialEq)]
pub struct MeowEvent {
    pub payload: EventPayload,
    pub meta: AgentEventMeta,
}

impl MeowEvent {
    pub fn new(payload: EventPayload) -> Self {
        Self {
            payload,
            meta: AgentEventMeta::default(),
        }
    }

    pub fn with_meta(payload: EventPayload, meta: AgentEventMeta) -> Self {
        Self { payload, meta }
    }

    /// 变体的 `type` 值。
    pub fn tag(&self) -> &'static str {
        self.payload.tag()
    }

    /// `JSON.stringify(event)` 的等价文本。
    ///
    /// 序列化路径上没有任何会失败的构造（键都是 `&'static str`、数字走 `RawValue`），
    /// 所以这里直接给 `String`；真出错只可能是序列化器本身坏了，属于编程错误。
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).expect("MeowEvent 序列化不应失败")
    }

    /// `JSON.stringify({ ...event, seq })` 的等价文本（seq 在末尾）。
    pub fn to_json_string_with_seq(&self, seq: u64) -> String {
        serde_json::to_string(&WithSeq::new(self, seq)).expect("MeowEvent 序列化不应失败")
    }

    /// `JSON.stringify({ ...event, traceId, seq })` 的等价文本（广播口径）。
    pub fn to_json_string_with_frame(&self, trace_id: &str, seq: u64) -> String {
        serde_json::to_string(&WithFrame::new(self, trace_id, seq))
            .expect("MeowEvent 序列化不应失败")
    }

    /// 从线上 JSON 文本还原（meta 键与变体字段都会被正确归位）。
    pub fn from_json_str(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}

impl From<EventPayload> for MeowEvent {
    fn from(payload: EventPayload) -> Self {
        Self::new(payload)
    }
}
