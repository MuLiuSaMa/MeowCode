//! 诊断写入侧：把回合事件翻译成 [`TraceRing`] 里的 span 与提示词轨迹。
//!
//! 读侧在 `meow-core::diagnostics`（`TraceRing`）与 `routes_diagnostics`；本模块只负责
//! 「Node runtime 的三个写入点」在 Rust 的落点：
//!
//! - `src/agent/trace.ts` 的 `startSpan` / `endSpan`：turn / llm / tool 三层 span
//!   （`runtime.ts:3748` / `:5037` / `:8698` / `:8734`）；
//! - `src/agent/prompt-trajectory.ts` 的 `record()`（`runtime.ts:5026`）：每次请求的
//!   system 分段 + 工具目录快照；
//! - `src/agent/runtime.ts:10000` 的 `promptVersion` 指纹。
//!
//! 采集入口只有两个：回合起止（`HostSession::run_turn` → [`DiagnosticsWriter::begin_turn`] /
//! [`DiagnosticsWriter::end_turn`]）与 `ServerTurnHost::emit`（[`DiagnosticsWriter::on_event`]）。
//! LLM span 的起点在 `ServerTurnHost::client()`：那是 core 每次真正发请求的调用点
//! （`turn.rs:515`），与 Node 在 `streamChatCompletion` 前 `startSpan` 的位置一致。
//!
//! # 与 Node 的已知差异
//!
//! - Node 的时间戳直接 `Date.now()`；这里同样用系统时钟，**不**消耗宿主注入的
//!   `TurnClock`。脚本化时钟每调用一次就前进一格，会让事件里的 `durationMs` /
//!   `endedAt` 全部错位，诊断不能掺进回合契约。
//! - `llm` span 的 `finishReason` 在 Rust 的事件流里没有（`message_complete` 不带它），
//!   所以结束属性只带 `inputTokens` / `outputTokens` / `cacheReadTokens` / `cacheWriteTokens`。
//! - 上下文溢出的摘要 / 工具纪要请求也会走 `host.client()`。`compaction_started` 与
//!   `compaction_completed` / `compaction_failed` 之间跳过采集；工具纪要
//!   （`escalation::digest`）没有事件，极端溢出路径可能多出一条 llm span。
//! - `PromptTrajectoryEntry.roundId` 取 core 为本次尝试生成的 id（`turn.rs:500` 的
//!   `attempt_id`，也就是 `usage` 事件里的 `roundId`）：`ServerTurnHost::next_uuid`
//!   把最近一个 id 交给本模块，`client()` 时消费它。
//! - Node 的 `session.traceId` 缺省回落到会话 id（`session-store.ts:188`），这里同口径。
//! - 提示词轨迹的 system 分段只来自回合起点的 `TurnPlan.messages`；回合中途插件改写
//!   system / tools 不会反映到后续条目（Node 会按真实请求重新取）。
//!
//! 本模块的 span 形状（键序、可选键、错误截断、status 兜底）全部由
//! [`TraceRing::start_span`] / [`TraceRing::end_span`] 按 `trace.ts` 的口径生成，
//! 这里只负责提供字段值。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use meow_core::diagnostics::{
    ActiveTraceSpan, PromptSegmentRecord, PromptToolRecord, PromptTrajectoryEntry, PromptVersion,
    SpanEnd, SpanStart, TraceRing, TraceSpanKind, TraceSpanStatus,
};
use meow_events::{EventPayload, MeowEvent, ReconnectPhase, TurnStatus, Usage};
use meow_session::IdSource;
use meow_session::RandomIds;
use meow_session::json::{JsObject, JsString, JsValue};
use serde_json::Value;

/// 回合起点交给写入侧的静态信息（`TurnPlan` 里与诊断相关的字段）。
pub struct TurnTraceInput<'a> {
    pub session_id: &'a str,
    pub trace_id: &'a str,
    pub turn_id: &'a str,
    pub provider: &'a Value,
    pub messages: &'a [Value],
    pub tools: &'a [Value],
    pub approval_mode: &'a str,
}

/// 进程级诊断缓冲的写入手柄：`Arc` 共享，所有方法取 `&self`。
///
/// `ServerTurnHost` 持有一份，`HostSession::run_turn` 在回合起止调用；
/// `emit` / `client` / `next_uuid` 只做增量更新。
#[derive(Clone)]
pub struct DiagnosticsWriter {
    inner: Arc<WriterInner>,
}

struct WriterInner {
    ring: Arc<TraceRing>,
    state: Mutex<WriterState>,
}

#[derive(Default)]
struct WriterState {
    ids: RandomIds,
    turn: Option<ActiveTurn>,
    /// `turn.rs:500` 生成的尝试 id：下一个真正请求的 `roundId`。
    pending_round_id: Option<String>,
}

struct ActiveTurn {
    session_id: String,
    trace_id: String,
    turn_id: String,
    provider_id: String,
    model: String,
    protocol: String,
    system_texts: Vec<JsString>,
    has_instructions: bool,
    prompt_version: PromptVersion,
    tool_records: Vec<PromptToolRecord>,
    tools_count: usize,
    /// 下一次请求的 `messages` 条数估计（`plan.messages.len() + 本轮用户消息` 起算，
    /// 每个 assistant / tool 消息各加一）。
    message_count: usize,
    assistant_counted: bool,
    turn_span: Option<ActiveTraceSpan>,
    llm_span: Option<ActiveTraceSpan>,
    tool_spans: BTreeMap<String, ActiveTraceSpan>,
    files: usize,
    compaction: bool,
}

impl Default for DiagnosticsWriter {
    /// 没有接线时写一个私有环：回合照跑，`/diagnostics/*` 读不到（与 `detached` 同义）。
    fn default() -> Self {
        Self::detached()
    }
}

impl DiagnosticsWriter {
    pub fn new(ring: Arc<TraceRing>) -> Self {
        Self {
            inner: Arc::new(WriterInner {
                ring,
                state: Mutex::new(WriterState::default()),
            }),
        }
    }

    /// 没有接 `AppState.inner.diagnostics` 的宿主（测试 / 旁路会话）：写入一个私有环，
    /// 行为不变，只是 `/diagnostics/*` 看不到。
    pub fn detached() -> Self {
        Self::new(Arc::new(TraceRing::new()))
    }

    pub fn ring(&self) -> &Arc<TraceRing> {
        &self.inner.ring
    }

    fn state(&self) -> MutexGuard<'_, WriterState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `TurnHost::next_uuid` 的旁路：core 每次真正发请求前都会先取一个尝试 id
    /// （`turn.rs:500`），这里记下它给下一个 [`Self::on_request_start`] 当 `roundId`。
    pub fn note_uuid(&self, uuid: &str) {
        self.state().pending_round_id = Some(uuid.to_owned());
    }

    /// 回合开始：切当前会话、写 `promptVersion`、开 turn span。
    pub fn begin_turn(&self, input: TurnTraceInput<'_>) {
        let previous = { self.state().turn.take() };
        if let Some(previous) = previous {
            self.finish(previous, TraceSpanStatus::Error, None);
        }

        let system_texts: Vec<JsString> = input
            .messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
            .map(|message| js_text(message.get("content")))
            .collect();
        // `systemMessages()` 的顺序是「基线 → instructions → 增量段」（`runtime.ts:9988`）。
        // 指令段有固定抬头，用它区分「第二条是 instructions」还是「没有 instructions 的 segment[0]」。
        let has_instructions = system_texts.get(1).is_some_and(|text| {
            text.to_string_lossy()
                .starts_with(meow_prompt::instructions::INSTRUCTIONS_PREFIX)
        });
        let prompt_version = prompt_version_for(&system_texts, has_instructions);
        let tool_records = prompt_tool_records(input.tools);
        let provider_id = string_field(input.provider, "id");
        let model = string_field(input.provider, "model");
        let protocol = {
            let raw = string_field(input.provider, "protocol");
            if raw.is_empty() {
                "openai-chat-completions".to_owned()
            } else {
                raw
            }
        };
        let trace_id = input.trace_id.to_owned();

        self.inner
            .ring
            .begin_session(input.session_id, trace_id.clone());
        self.inner.ring.set_prompt_version(prompt_version.clone());

        let mut attributes = JsObject::new();
        attributes.set("provider", JsValue::from(provider_id.clone()));
        attributes.set("model", JsValue::from(model.clone()));
        attributes.set("approvalMode", JsValue::from(input.approval_mode));
        let turn_span = self.inner.ring.start_span(
            SpanStart::new(trace_id.clone(), TraceSpanKind::Turn, "prompt")
                .with_attributes(attributes),
        );

        let turn = ActiveTurn {
            session_id: input.session_id.to_owned(),
            trace_id,
            turn_id: input.turn_id.to_owned(),
            provider_id,
            model,
            protocol,
            system_texts,
            has_instructions,
            prompt_version,
            tool_records,
            tools_count: input.tools.len(),
            message_count: input.messages.len() + 1,
            assistant_counted: false,
            turn_span: Some(turn_span),
            llm_span: None,
            tool_spans: BTreeMap::new(),
            files: 0,
            compaction: false,
        };
        self.state().turn = Some(turn);
    }

    /// 每次真正发往 provider 的请求之前（`ServerTurnHost::client()`）：
    /// 开 llm span，并记一条提示词轨迹。
    pub fn on_request_start(&self) {
        let mut state = self.state();
        let round_id = match state.pending_round_id.take() {
            Some(uuid) => uuid,
            None => state.ids.next_uuid(),
        };
        let entry_id = state.ids.next_uuid();
        let Some(turn) = state.turn.as_mut() else {
            return;
        };
        if turn.compaction {
            return;
        }
        // 上一请求没有终止事件（provider 没报 usage）：按正常结束补一条，别把它并进这一条。
        self.close_llm(turn, TraceSpanStatus::Ok, None, JsObject::new());

        let mut attributes = JsObject::new();
        attributes.set("provider", JsValue::from(turn.provider_id.clone()));
        attributes.set("protocol", JsValue::from(turn.protocol.clone()));
        attributes.set("messages", JsValue::from(turn.message_count));
        attributes.set("tools", JsValue::from(turn.tools_count));
        let span = self.inner.ring.start_span(
            SpanStart::new(
                turn.trace_id.clone(),
                TraceSpanKind::Llm,
                turn.model.clone(),
            )
            .with_attributes(attributes),
        );
        turn.llm_span = Some(span);
        turn.assistant_counted = false;

        let entry = PromptTrajectoryEntry {
            id: entry_id,
            session_id: turn.session_id.clone(),
            turn_id: Some(turn.turn_id.clone()),
            round_id,
            provider_id: turn.provider_id.clone(),
            model: turn.model.clone(),
            protocol: turn.protocol.clone(),
            created_at: now_ms(),
            prompt_version: turn.prompt_version.clone(),
            segments: build_segments(&turn.system_texts, turn.has_instructions),
            tools: turn.tool_records.clone(),
            diff: None,
        };
        self.inner.ring.record_prompt(entry);
    }

    /// 回合事件（`ServerTurnHost::emit`）：tool / llm 的起止与终态都在这里。
    pub fn on_event(&self, event: &MeowEvent) {
        let mut state = self.state();
        let Some(turn) = state.turn.as_mut() else {
            return;
        };
        match &event.payload {
            EventPayload::ToolStarted(started) if started.session_id == turn.session_id => {
                if !turn.assistant_counted {
                    turn.message_count += 1;
                    turn.assistant_counted = true;
                }
                let mut attributes = JsObject::new();
                attributes.set("callId", JsValue::from(started.call_id.clone()));
                if is_parallel_read_tool(&started.tool) {
                    attributes.set("parallel", JsValue::Bool(true));
                }
                let span = self.inner.ring.start_span(
                    SpanStart::new(
                        turn.trace_id.clone(),
                        TraceSpanKind::Tool,
                        started.tool.clone(),
                    )
                    .with_attributes(attributes),
                );
                turn.tool_spans.insert(started.call_id.clone(), span);
            }
            EventPayload::ToolFinished(finished) if finished.session_id == turn.session_id => {
                if let Some(span) = turn.tool_spans.remove(&finished.call_id) {
                    let status = if finished.ok {
                        TraceSpanStatus::Ok
                    } else {
                        TraceSpanStatus::Error
                    };
                    self.inner
                        .ring
                        .end_span(span, SpanEnd::new().status(status));
                }
                turn.message_count += 1;
            }
            EventPayload::Usage(usage) if usage.session_id == turn.session_id => {
                if usage.retracted == Some(true) {
                    self.close_llm(turn, TraceSpanStatus::Error, None, JsObject::new());
                } else if usage.r#final == Some(true) {
                    self.close_llm(turn, TraceSpanStatus::Ok, None, usage_attributes(usage));
                }
            }
            EventPayload::MessageComplete(complete) if complete.session_id == turn.session_id => {
                self.close_llm(turn, TraceSpanStatus::Ok, None, JsObject::new());
            }
            EventPayload::ErrorEvent(error) if error.session_id == turn.session_id => {
                self.close_llm(
                    turn,
                    TraceSpanStatus::Error,
                    Some(error.message.clone()),
                    JsObject::new(),
                );
            }
            EventPayload::Reconnect(reconnect) if reconnect.session_id == turn.session_id => {
                if reconnect.phase == ReconnectPhase::Started {
                    self.close_llm(
                        turn,
                        TraceSpanStatus::Error,
                        reconnect.reason.clone(),
                        JsObject::new(),
                    );
                }
            }
            EventPayload::CompactionStarted(started) if started.session_id == turn.session_id => {
                turn.compaction = true;
                self.close_llm(turn, TraceSpanStatus::Error, None, JsObject::new());
            }
            EventPayload::CompactionCompleted(completed)
                if completed.session_id == turn.session_id =>
            {
                turn.compaction = false;
            }
            EventPayload::CompactionFailed(failed) if failed.session_id == turn.session_id => {
                turn.compaction = false;
            }
            EventPayload::TurnComplete(complete) if complete.session_id == turn.session_id => {
                turn.files = complete.files.as_ref().map_or(0, Vec::len);
                let status = match complete.status {
                    Some(TurnStatus::Completed) => TraceSpanStatus::Ok,
                    Some(TurnStatus::Aborted) => TraceSpanStatus::Aborted,
                    _ => TraceSpanStatus::Error,
                };
                self.close_llm(turn, status, None, JsObject::new());
                self.close_tools(turn, status);
            }
            _ => {}
        }
    }

    /// 回合结束（`HostSession::run_turn` 拿到 core 的 outcome 之后）：收掉残留 span、
    /// 写 turn span。
    pub fn end_turn(&self, status: &str, error: Option<&str>, aborted: bool) {
        let turn = { self.state().turn.take() };
        let Some(turn) = turn else {
            return;
        };
        let span_status = if aborted || status == "aborted" {
            TraceSpanStatus::Aborted
        } else if status == "completed" {
            TraceSpanStatus::Ok
        } else {
            TraceSpanStatus::Error
        };
        self.finish(turn, span_status, error);
    }

    fn finish(&self, mut turn: ActiveTurn, status: TraceSpanStatus, error: Option<&str>) {
        self.close_llm(&mut turn, status, error.map(str::to_owned), JsObject::new());
        self.close_tools(&mut turn, status);
        if let Some(span) = turn.turn_span.take() {
            let mut attributes = JsObject::new();
            attributes.set("files", JsValue::from(turn.files));
            let mut end = SpanEnd::new().status(status).attributes(attributes);
            if let Some(text) = error {
                end = end.error(text);
            }
            self.inner.ring.end_span(span, end);
        }
    }

    fn close_llm(
        &self,
        turn: &mut ActiveTurn,
        status: TraceSpanStatus,
        error: Option<String>,
        attributes: JsObject,
    ) {
        let Some(span) = turn.llm_span.take() else {
            return;
        };
        let mut end = SpanEnd::new().status(status);
        if let Some(text) = error {
            end = end.error(text);
        }
        if !attributes.is_empty() {
            end = end.attributes(attributes);
        }
        self.inner.ring.end_span(span, end);
    }

    fn close_tools(&self, turn: &mut ActiveTurn, status: TraceSpanStatus) {
        let spans: Vec<ActiveTraceSpan> = turn.tool_spans.values().cloned().collect();
        turn.tool_spans.clear();
        for span in spans {
            self.inner
                .ring
                .end_span(span, SpanEnd::new().status(status));
        }
    }
}

/// `system` 内容的 `textOf()`：纯字符串，或 `[{ type: "text", text }]` 块数组的拼接。
fn js_text(content: Option<&Value>) -> JsString {
    match content {
        Some(Value::String(text)) => JsString::from(text.clone()),
        Some(Value::Array(parts)) => {
            let mut text = String::new();
            for part in parts {
                if let Some(value) = part.get("text").and_then(Value::as_str) {
                    text.push_str(value);
                }
            }
            JsString::from(text)
        }
        _ => JsString::default(),
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// `runtime.ts:10000` 的 `promptVersion`：基线 / instructions / 增量段各取 8 位短哈希。
fn prompt_version_for(system_texts: &[JsString], has_instructions: bool) -> PromptVersion {
    let baseline = system_texts
        .first()
        .map(short_hash)
        .unwrap_or_else(|| short_hash(&JsString::default()));
    let instructions = if has_instructions {
        system_texts.get(1).map(short_hash)
    } else {
        None
    };
    let start = usize::from(has_instructions) + usize::from(!system_texts.is_empty());
    let segments = system_texts.iter().skip(start).map(short_hash).collect();
    PromptVersion {
        baseline,
        instructions,
        segments,
    }
}

fn build_segments(system_texts: &[JsString], has_instructions: bool) -> Vec<PromptSegmentRecord> {
    system_texts
        .iter()
        .enumerate()
        .map(|(index, text)| {
            PromptSegmentRecord::from_text(
                index,
                PromptSegmentRecord::label_for(index, has_instructions),
                text.clone(),
                sha1_hex16(&text.to_string_lossy()),
            )
        })
        .collect()
}

/// `prompt-trajectory.ts` 的工具目录快照：描述与 Schema 只留长度，整条 `function` 留指纹。
fn prompt_tool_records(tools: &[Value]) -> Vec<PromptToolRecord> {
    let mut records = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let Some(function) = tool.get("function") else {
            continue;
        };
        let name = string_field(function, "name");
        let description = string_field(function, "description");
        let parameters = match function.get("parameters") {
            Some(value) if !value.is_null() => value.clone(),
            _ => Value::Object(serde_json::Map::new()),
        };
        let schema = serde_json::to_string(&parameters).unwrap_or_else(|_| "{}".to_owned());
        let function_text = serde_json::to_string(function).unwrap_or_else(|_| String::new());
        records.push(PromptToolRecord {
            index,
            name,
            description_length: JsString::from(description).len(),
            schema_length: JsString::from(schema).len(),
            sha1: sha1_hex16(&function_text),
        });
    }
    records
}

/// `runtime.ts:10000` 的 `short()`：`(hash * 31 + charCode) | 0` 后取无符号十六进制前 8 位。
fn short_hash(text: &JsString) -> String {
    let mut hash: i32 = 0;
    for unit in text.units() {
        hash = hash.wrapping_mul(31).wrapping_add(i32::from(*unit));
    }
    format!("{:08x}", hash as u32)
}

/// `createHash("sha1").update(text).digest("hex").slice(0, 16)`（UTF-8 字节）。
fn sha1_hex16(text: &str) -> String {
    let digest = sha1(text.as_bytes());
    let mut hex = String::with_capacity(40);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex.truncate(16);
    hex
}

fn sha1(bytes: &[u8]) -> [u8; 20] {
    let mut message = bytes.to_vec();
    let bit_length = (bytes.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_be_bytes());

    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    for chunk in message.chunks_exact(64) {
        let mut words = [0_u32; 80];
        for (index, slot) in words.iter_mut().take(16).enumerate() {
            let offset = index * 4;
            *slot = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for index in 16..80 {
            words[index] =
                (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                    .rotate_left(1);
        }

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;
        for (index, word) in words.iter().enumerate() {
            let (function, constant) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(function)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut digest = [0_u8; 20];
    for (chunk, word) in digest.chunks_exact_mut(4).zip([h0, h1, h2, h3, h4]) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn usage_attributes(usage: &Usage) -> JsObject {
    let mut attributes = JsObject::new();
    if let Some(value) = usage.input_tokens {
        attributes.set("inputTokens", JsValue::number(value.value()));
    }
    if let Some(value) = usage.output_tokens {
        attributes.set("outputTokens", JsValue::number(value.value()));
    }
    if let Some(value) = usage.cache_read_tokens {
        attributes.set("cacheReadTokens", JsValue::number(value.value()));
    }
    if let Some(value) = usage.cache_write_tokens {
        attributes.set("cacheWriteTokens", JsValue::number(value.value()));
    }
    attributes
}

fn is_parallel_read_tool(name: &str) -> bool {
    meow_core::tools::READ_ONLY_PARALLEL_TOOLS.contains(&name)
}

/// `Date.now()`：诊断自己的时钟，不碰宿主的 `TurnClock`。
fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meow_events::{JsNumber, MessageComplete, ToolFinished, ToolStarted, TurnComplete};

    fn provider() -> Value {
        serde_json::json!({
            "id": "p",
            "model": "m",
            "protocol": "openai-chat-completions"
        })
    }

    fn messages() -> Vec<Value> {
        vec![
            serde_json::json!({"role": "system", "content": "You are a test."}),
            serde_json::json!({"role": "user", "content": "hi"}),
        ]
    }

    fn tools() -> Vec<Value> {
        vec![serde_json::json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file.",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }
        })]
    }

    fn begin(writer: &DiagnosticsWriter, session_id: &str, trace_id: &str) {
        writer.begin_turn(TurnTraceInput {
            session_id,
            trace_id,
            turn_id: "turn-1",
            provider: &provider(),
            messages: &messages(),
            tools: &tools(),
            approval_mode: "auto",
        });
    }

    fn tool_started(call_id: &str, tool: &str) -> MeowEvent {
        MeowEvent::new(EventPayload::ToolStarted(ToolStarted {
            session_id: "s1".to_owned(),
            call_id: call_id.to_owned(),
            tool: tool.to_owned(),
            input: serde_json::Value::Null.into(),
        }))
    }

    fn tool_finished(call_id: &str, ok: bool) -> MeowEvent {
        MeowEvent::new(EventPayload::ToolFinished(ToolFinished {
            session_id: "s1".to_owned(),
            call_id: call_id.to_owned(),
            ok,
        }))
    }

    fn usage_final(input: f64, output: f64) -> MeowEvent {
        MeowEvent::new(EventPayload::Usage(Usage {
            session_id: "s1".to_owned(),
            round_id: "round-1".to_owned(),
            r#final: Some(true),
            retracted: None,
            source: None,
            model: Some("m".to_owned()),
            input_tokens: Some(JsNumber::from(input)),
            uncached_input_tokens: None,
            output_tokens: Some(JsNumber::from(output)),
            cache_read_tokens: Some(JsNumber::from(4.0)),
            cache_write_tokens: None,
            cache_state: None,
            cache_reason: None,
        }))
    }

    #[test]
    fn turn_and_tool_spans_use_the_node_names_and_attributes() {
        let writer = DiagnosticsWriter::default();
        begin(&writer, "s1", "trace-1");
        writer.on_event(&tool_started("c1", "read_file"));
        writer.on_event(&tool_finished("c1", true));
        writer.on_event(&tool_started("c2", "write_file"));
        writer.on_event(&tool_finished("c2", false));
        writer.end_turn("completed", None, false);

        let spans = writer.ring().list_spans(10);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].kind, TraceSpanKind::Tool);
        assert_eq!(spans[0].name, "read_file");
        assert_eq!(spans[0].status, TraceSpanStatus::Ok);
        assert_eq!(spans[0].trace_id, "trace-1");
        assert_eq!(
            spans[0]
                .attributes
                .as_ref()
                .and_then(|attributes| attributes.get("callId"))
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .as_deref(),
            Some("c1")
        );
        assert_eq!(
            spans[0]
                .attributes
                .as_ref()
                .and_then(|attributes| attributes.get("parallel")),
            Some(&JsValue::Bool(true))
        );
        assert_eq!(spans[1].name, "write_file");
        assert_eq!(spans[1].status, TraceSpanStatus::Error);
        assert!(
            spans[1]
                .attributes
                .as_ref()
                .is_none_or(|attributes| !attributes.has("parallel"))
        );

        let turn = spans.last().expect("turn span");
        assert_eq!(turn.kind, TraceSpanKind::Turn);
        assert_eq!(turn.name, "prompt");
        assert_eq!(turn.status, TraceSpanStatus::Ok);
        let attributes = turn.attributes.as_ref().expect("turn attributes");
        assert_eq!(
            attributes
                .get("provider")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .as_deref(),
            Some("p")
        );
        assert_eq!(
            attributes
                .get("model")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .as_deref(),
            Some("m")
        );
        assert_eq!(
            attributes
                .get("approvalMode")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .as_deref(),
            Some("auto")
        );
        assert_eq!(attributes.get("files"), Some(&JsValue::Number(0.0)));
    }

    #[test]
    fn llm_span_closes_on_final_usage_and_carries_token_attributes() {
        let writer = DiagnosticsWriter::default();
        begin(&writer, "s1", "trace-1");
        writer.note_uuid("round-1");
        writer.on_request_start();
        writer.on_event(&usage_final(120.0, 8.0));
        writer.on_event(&MeowEvent::new(EventPayload::MessageComplete(
            MessageComplete {
                session_id: "s1".to_owned(),
                text: "hi".to_owned(),
                reasoning: None,
                thinking_ms: None,
            },
        )));
        writer.end_turn("completed", None, false);

        let spans = writer.ring().list_spans(10);
        let llm = spans
            .iter()
            .find(|span| span.kind == TraceSpanKind::Llm)
            .expect("llm span");
        assert_eq!(llm.name, "m");
        assert_eq!(llm.status, TraceSpanStatus::Ok);
        let attributes = llm.attributes.as_ref().expect("attributes");
        assert_eq!(attributes.get("inputTokens"), Some(&JsValue::Number(120.0)));
        assert_eq!(attributes.get("outputTokens"), Some(&JsValue::Number(8.0)));
        assert_eq!(
            attributes.get("cacheReadTokens"),
            Some(&JsValue::Number(4.0))
        );
        assert_eq!(
            attributes
                .get("provider")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .as_deref(),
            Some("p")
        );

        let prompt = writer.ring().list_prompt(20);
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0].round_id, "round-1");
    }

    #[test]
    fn prompt_trajectory_labels_truncates_and_isolates_by_session() {
        let writer = DiagnosticsWriter::default();
        let baseline = "You are a test.";
        let instructions = format!(
            "{} follow the workspace",
            meow_prompt::instructions::INSTRUCTIONS_PREFIX
        );
        let long_segment = "中".repeat(meow_core::diagnostics::MAX_SEGMENT_CHARS + 1);
        let messages = vec![
            serde_json::json!({"role": "system", "content": baseline}),
            serde_json::json!({"role": "system", "content": instructions}),
            serde_json::json!({"role": "system", "content": long_segment}),
        ];
        writer.begin_turn(TurnTraceInput {
            session_id: "s1",
            trace_id: "trace-1",
            turn_id: "turn-1",
            provider: &provider(),
            messages: &messages,
            tools: &tools(),
            approval_mode: "auto",
        });
        writer.on_request_start();
        writer.end_turn("completed", None, false);

        let prompt = writer.ring().list_prompt(20);
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0].segments.len(), 3);
        assert_eq!(prompt[0].segments[0].label, "baseline");
        assert_eq!(prompt[0].segments[0].text.to_string_lossy(), baseline);
        assert_eq!(prompt[0].segments[1].label, "instructions");
        assert_eq!(prompt[0].segments[2].label, "segment[0]");
        assert_eq!(
            prompt[0].segments[2].length,
            meow_core::diagnostics::MAX_SEGMENT_CHARS + 1
        );
        assert_eq!(
            prompt[0].segments[2].text.len(),
            meow_core::diagnostics::MAX_SEGMENT_CHARS
        );
        assert!(prompt[0].segments[2].truncated);
        assert_eq!(prompt[0].tools.len(), 1);
        assert_eq!(prompt[0].tools[0].name, "read_file");
        assert_eq!(
            prompt[0].prompt_version.instructions,
            Some(short_hash(&JsString::from(instructions.clone())))
        );
        assert_eq!(
            prompt[0].prompt_version.baseline,
            short_hash(&JsString::from(baseline))
        );
        assert_eq!(
            prompt[0].prompt_version.segments,
            vec![short_hash(&JsString::from(long_segment))]
        );

        // 另一条会话的桶不串：切过去之后 list 只看当前会话，但旧桶计数还在。
        writer.begin_turn(TurnTraceInput {
            session_id: "s2",
            trace_id: "trace-2",
            turn_id: "turn-2",
            provider: &provider(),
            messages: &messages,
            tools: &tools(),
            approval_mode: "auto",
        });
        writer.on_request_start();
        writer.end_turn("completed", None, false);
        assert_eq!(writer.ring().prompt_count("s1"), 1);
        assert_eq!(writer.ring().prompt_count("s2"), 1);
        let current = writer.ring().list_prompt(20);
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].session_id, "s2");
    }

    #[test]
    fn prompt_trajectory_keeps_only_the_last_twenty_per_session() {
        let writer = DiagnosticsWriter::default();
        begin(&writer, "s1", "trace-1");
        for _ in 0..25 {
            writer.on_request_start();
        }
        writer.end_turn("completed", None, false);
        assert_eq!(writer.ring().prompt_count("s1"), 20);
        let prompt = writer.ring().list_prompt(20);
        assert_eq!(prompt.len(), 20);
        assert!(prompt[0].diff.is_some(), "从第二条起带 diff");
    }

    #[test]
    fn span_ring_evicts_the_oldest_beyond_500() {
        let writer = DiagnosticsWriter::default();
        begin(&writer, "s1", "trace-1");
        for index in 0..510 {
            let call_id = format!("call-{index}");
            writer.on_event(&tool_started(&call_id, "read_file"));
            writer.on_event(&tool_finished(&call_id, true));
        }
        assert_eq!(writer.ring().span_count(), 500);
        let spans = writer.ring().list_spans(500);
        let first_call = spans[0]
            .attributes
            .as_ref()
            .and_then(|attributes| attributes.get("callId"))
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy);
        assert_eq!(first_call.as_deref(), Some("call-10"));
        writer.end_turn("completed", None, false);
    }

    #[test]
    fn aborted_end_closes_open_spans_as_aborted() {
        let writer = DiagnosticsWriter::default();
        begin(&writer, "s1", "trace-1");
        writer.on_request_start();
        writer.on_event(&tool_started("c1", "read_file"));
        writer.end_turn("error", Some("aborted by user"), true);

        let spans = writer.ring().list_spans(10);
        assert!(
            spans
                .iter()
                .all(|span| span.status == TraceSpanStatus::Aborted)
        );
        let tool = spans
            .iter()
            .find(|span| span.kind == TraceSpanKind::Tool)
            .expect("tool span");
        assert!(tool.error.is_none(), "工具 span 没有抛出的错误文本");
    }

    #[test]
    fn compaction_requests_do_not_open_llm_spans() {
        let writer = DiagnosticsWriter::default();
        begin(&writer, "s1", "trace-1");
        writer.on_event(&MeowEvent::new(EventPayload::CompactionStarted(
            meow_events::CompactionStarted {
                session_id: "s1".to_owned(),
            },
        )));
        writer.on_request_start();
        writer.on_event(&MeowEvent::new(EventPayload::CompactionCompleted(
            meow_events::CompactionCompleted {
                session_id: "s1".to_owned(),
                summary: "summary".to_owned(),
            },
        )));
        writer.on_request_start();
        writer.end_turn("completed", None, false);
        let llm = writer
            .ring()
            .list_spans(10)
            .into_iter()
            .filter(|span| span.kind == TraceSpanKind::Llm)
            .count();
        assert_eq!(llm, 1);
        assert_eq!(writer.ring().prompt_count("s1"), 1);
    }

    #[test]
    fn hashes_match_the_node_vectors() {
        assert_eq!(short_hash(&JsString::default()), "00000000");
        assert_eq!(short_hash(&JsString::from("a".to_owned())), "00000061");
        assert_eq!(short_hash(&JsString::from("abc".to_owned())), "00017862");
        assert_eq!(sha1_hex16(""), "da39a3ee5e6b4b0d");
        assert_eq!(sha1_hex16("abc"), "a9993e364706816a");
        assert_eq!(
            sha1_hex16("The quick brown fox jumps over the lazy dog"),
            "2fd4e1c67a2d28fc"
        );
    }

    #[test]
    fn turn_complete_files_attribute_counts_changed_files() {
        let writer = DiagnosticsWriter::default();
        begin(&writer, "s1", "trace-1");
        writer.on_event(&MeowEvent::new(EventPayload::TurnComplete(TurnComplete {
            session_id: "s1".to_owned(),
            status: Some(TurnStatus::Completed),
            turn_id: Some("turn-1".to_owned()),
            duration_ms: Some(JsNumber::from(10.0)),
            ended_at: Some("2026-12-11T00:00:00.000Z".to_owned()),
            turn_usage: None,
            files: Some(vec![
                meow_events::TurnFileChangeStat {
                    path: "a.txt".to_owned(),
                    added: JsNumber::from(1.0),
                    removed: JsNumber::from(0.0),
                },
                meow_events::TurnFileChangeStat {
                    path: "b.txt".to_owned(),
                    added: JsNumber::from(2.0),
                    removed: JsNumber::from(1.0),
                },
            ]),
            checkpoint_id: None,
            can_rewind: None,
        })));
        writer.end_turn("completed", None, false);
        let turn = writer
            .ring()
            .list_spans(10)
            .into_iter()
            .find(|span| span.kind == TraceSpanKind::Turn)
            .expect("turn span");
        assert_eq!(
            turn.attributes
                .as_ref()
                .and_then(|attributes| attributes.get("files")),
            Some(&JsValue::Number(2.0))
        );
    }
}
