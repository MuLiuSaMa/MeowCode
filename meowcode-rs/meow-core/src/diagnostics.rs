//! 诊断环形缓冲：`GET /diagnostics/{summary,traces,prompt}` 的数据底座。
//!
//! 对齐三段 Node 实现：
//! - `src/agent/trace.ts` 的 `TraceRecorder`：span 环形缓冲 500 条，`list(limit)` 取尾部
//!   （旧 → 新），`summary()` 对**全量** span 聚合（不是最近 N 条）；
//! - `src/agent/prompt-trajectory.ts` 的 `PromptTrajectoryRecorder`：按会话各留 20 条请求
//!   快照，`list(sessionId, limit)` 取尾部，`record()` 顺带算出与上一条的 diff；
//! - `src/agent/runtime.ts:2359-2374` 的四个 getter（`getTraceId` / `getTraceSpans` /
//!   `getTraceSummary` / `getPromptTrajectory`）与 `promptVersion` getter（`:10000`），
//!   以及 `src/server/server.ts:1410-1452` 三条路由的 limit 夹取。
//!
//! 键序一律按 Node 的对象字面量 / 类型字段顺序拼（`TraceSpan::to_json` 等），
//! 序列化走 `meow_session::json`（`JSON.stringify` 的等价物：键序、数字写法、UTF-16 转义都对齐）。
//!
//! 与 Node 的差异只有并发模型：Node 在单线程事件循环里直接改数组，这里用 `Mutex` 包住，
//! 所有方法取 `&self`，`AppState` 里放 `Arc<TraceRing>` 就能被多个 handler 共享。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use meow_session::json::{JsObject, JsString, JsValue};

/// `trace.ts` 的 `TRACE_SPAN_CAPACITY`：span 环形缓冲上限。
pub const TRACE_SPAN_CAPACITY: usize = 500;
/// `prompt-trajectory.ts` 的 `MAX_TRAJECTORY_ENTRIES`：每个会话保留的请求数。
pub const PROMPT_TRAJECTORY_CAPACITY: usize = 20;
/// `trace.ts` 的 `ERROR_MESSAGE_MAX`：span 错误文本按 UTF-16 码元截断。
pub const ERROR_MESSAGE_MAX: usize = 300;
/// `prompt-trajectory.ts` 的 `MAX_SEGMENT_CHARS`：单段 system 文本上限。
pub const MAX_SEGMENT_CHARS: usize = 32_000;

/// `/diagnostics/traces` 的 `limit` 缺省值：只对非有限数（NaN / ±Infinity）生效。
pub const TRACE_LIMIT_DEFAULT: usize = 100;
/// `/diagnostics/traces` 的 `limit` 上限。
pub const TRACE_LIMIT_MAX: usize = 500;
/// `/diagnostics/prompt` 的 `limit` 缺省值。
pub const PROMPT_LIMIT_DEFAULT: usize = 20;
/// `/diagnostics/prompt` 的 `limit` 上限。
pub const PROMPT_LIMIT_MAX: usize = 50;
/// `/diagnostics/summary` 固定带最近 50 条 span（`target.getTraceSpans(50)`）。
pub const SUMMARY_SPAN_LIMIT: i64 = 50;

/// `/diagnostics/traces` 的 limit：`Number.isFinite(raw) ? Math.min(500, Math.max(1, Math.floor(raw))) : 100`。
///
/// 注意缺省参数在 Node 里是 `Number(null) === 0`，所以「不带 limit」落到 1，而不是 100；
/// 默认值只有 `NaN` / `Infinity` / `-Infinity` 才会用到。
pub fn clamp_trace_limit(raw: f64) -> usize {
    if !raw.is_finite() {
        return TRACE_LIMIT_DEFAULT;
    }
    raw.floor().clamp(1.0, TRACE_LIMIT_MAX as f64) as usize
}

/// `/diagnostics/prompt` 的 limit：`Math.min(50, Math.max(1, Math.floor(raw)))`，非有限数落 20。
pub fn clamp_prompt_limit(raw: f64) -> usize {
    if !raw.is_finite() {
        return PROMPT_LIMIT_DEFAULT;
    }
    raw.floor().clamp(1.0, PROMPT_LIMIT_MAX as f64) as usize
}

/// `TraceSpanKind`：字符串值就是 JSON 里的 `kind`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TraceSpanKind {
    Turn,
    Llm,
    Tool,
    Subagent,
    Approval,
}

impl TraceSpanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Llm => "llm",
            Self::Tool => "tool",
            Self::Subagent => "subagent",
            Self::Approval => "approval",
        }
    }
}

/// `TraceSpanStatus`：字符串值就是 JSON 里的 `status`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceSpanStatus {
    Ok,
    Error,
    Aborted,
}

impl TraceSpanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Aborted => "aborted",
        }
    }
}

/// 结束后的 span（`trace.ts:10-24` 的 `TraceSpan`）。
///
/// 字段顺序即 JSON 键序：`traceId, spanId, parentSpanId?, kind, name, startedAt, endedAt,
/// durationMs, status, attributes?, error?`。
#[derive(Clone, Debug, PartialEq)]
pub struct TraceSpan {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub kind: TraceSpanKind,
    pub name: String,
    pub started_at: f64,
    pub ended_at: f64,
    pub duration_ms: f64,
    pub status: TraceSpanStatus,
    pub attributes: Option<JsObject>,
    pub error: Option<JsString>,
}

impl TraceSpan {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("traceId", JsValue::from(self.trace_id.clone()));
        object.set("spanId", JsValue::from(self.span_id.clone()));
        if let Some(parent) = &self.parent_span_id {
            object.set("parentSpanId", JsValue::from(parent.clone()));
        }
        object.set("kind", JsValue::from(self.kind.as_str()));
        object.set("name", JsValue::from(self.name.clone()));
        object.set("startedAt", JsValue::number(self.started_at));
        object.set("endedAt", JsValue::number(self.ended_at));
        object.set("durationMs", JsValue::number(self.duration_ms));
        object.set("status", JsValue::from(self.status.as_str()));
        if let Some(attributes) = &self.attributes {
            object.set("attributes", JsValue::Object(attributes.clone()));
        }
        if let Some(error) = &self.error {
            object.set("error", JsValue::String(error.clone()));
        }
        JsValue::Object(object)
    }
}

/// `traceRecorder.startSpan()` 的入参（`trace.ts:60-75`）。
#[derive(Clone, Debug)]
pub struct SpanStart {
    pub trace_id: String,
    pub kind: TraceSpanKind,
    pub name: String,
    pub parent_span_id: Option<String>,
    pub attributes: Option<JsObject>,
}

impl SpanStart {
    pub fn new(trace_id: impl Into<String>, kind: TraceSpanKind, name: impl Into<String>) -> Self {
        Self {
            trace_id: trace_id.into(),
            kind,
            name: name.into(),
            parent_span_id: None,
            attributes: None,
        }
    }

    pub fn with_parent(mut self, parent_span_id: impl Into<String>) -> Self {
        self.parent_span_id = Some(parent_span_id.into());
        self
    }

    pub fn with_attributes(mut self, attributes: JsObject) -> Self {
        self.attributes = Some(attributes);
        self
    }
}

/// `traceRecorder.endSpan()` 的第二个参数（`trace.ts:77-83`）。
#[derive(Clone, Debug, Default)]
pub struct SpanEnd {
    pub status: Option<TraceSpanStatus>,
    /// `result.error` 的文本：Node 对 `Error` 取 `.message`，其余 `String(error)`。
    /// 这里由调用方先做这一步，本模块只负责 300 码元截断与状态兜底。
    pub error: Option<String>,
    pub attributes: Option<JsObject>,
}

impl SpanEnd {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn status(mut self, status: TraceSpanStatus) -> Self {
        self.status = Some(status);
        self
    }

    pub fn error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }

    pub fn attributes(mut self, attributes: JsObject) -> Self {
        self.attributes = Some(attributes);
        self
    }
}

/// 进行中的 span（`trace.ts:24-32` 的 `ActiveTraceSpan`）。
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveTraceSpan {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub kind: TraceSpanKind,
    pub name: String,
    pub started_at: f64,
    pub attributes: Option<JsObject>,
}

impl ActiveTraceSpan {
    /// `traceRecorder.endSpan()` 的纯函数部分：合并属性、截断错误、兜底 status。
    ///
    /// Node 的 `result.status ?? (errorText ? "error" : "ok")` 里 `errorText` 是空串时算
    /// 假值——既不算错误，也不写 `error` 键。这里同样把空串折叠成「没有错误」。
    pub fn finish(self, result: SpanEnd, ended_at: f64) -> TraceSpan {
        let error = result
            .error
            .map(|text| truncate_error_message(&text))
            .filter(|text| !text.is_empty());
        let status = result.status.unwrap_or(if error.is_some() {
            TraceSpanStatus::Error
        } else {
            TraceSpanStatus::Ok
        });
        TraceSpan {
            trace_id: self.trace_id,
            span_id: self.span_id,
            parent_span_id: self.parent_span_id,
            kind: self.kind,
            name: self.name,
            started_at: self.started_at,
            ended_at,
            duration_ms: ended_at - self.started_at,
            status,
            attributes: merge_attributes(self.attributes, result.attributes),
            error,
        }
    }
}

/// `trace.ts:34-40` 的 `TraceSummary`：键序 `total, errors, aborted, averageMs, maxMs, byKind`。
#[derive(Clone, Debug, PartialEq)]
pub struct TraceSummary {
    pub total: usize,
    pub errors: usize,
    pub aborted: usize,
    pub average_ms: f64,
    pub max_ms: f64,
    /// 按 span 首次出现的顺序排列（V8 对象键序），不是字母序。
    pub by_kind: Vec<(TraceSpanKind, usize)>,
}

impl TraceSummary {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("total", JsValue::from(self.total));
        object.set("errors", JsValue::from(self.errors));
        object.set("aborted", JsValue::from(self.aborted));
        object.set("averageMs", JsValue::number(self.average_ms));
        object.set("maxMs", JsValue::number(self.max_ms));
        let mut by_kind = JsObject::new();
        for (kind, count) in &self.by_kind {
            by_kind.set(kind.as_str(), JsValue::from(*count));
        }
        object.set("byKind", JsValue::Object(by_kind));
        JsValue::Object(object)
    }
}

/// `runtime.ts:10000` 的 `promptVersion`：`{ baseline, instructions, segments }`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptVersion {
    pub baseline: String,
    pub instructions: Option<String>,
    pub segments: Vec<String>,
}

impl PromptVersion {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("baseline", JsValue::from(self.baseline.clone()));
        object.set(
            "instructions",
            match &self.instructions {
                Some(text) => JsValue::from(text.clone()),
                None => JsValue::Null,
            },
        );
        object.set(
            "segments",
            JsValue::Array(
                self.segments
                    .iter()
                    .map(|text| JsValue::from(text.clone()))
                    .collect(),
            ),
        );
        JsValue::Object(object)
    }
}

/// `prompt-trajectory.ts` 的 `PromptSegmentRecord`。
///
/// 键序：`index, label, length, sha1, text, truncated?`；`truncated` 只在截断时出现。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptSegmentRecord {
    pub index: usize,
    pub label: String,
    /// 未截断前的 UTF-16 码元长度（`text.length`）。
    pub length: usize,
    pub sha1: String,
    pub text: JsString,
    pub truncated: bool,
}

impl PromptSegmentRecord {
    /// 按 Node 的口径组装一条：`length` 取原文长度，`text` 截到 32000 码元，截断时带 `truncated`。
    pub fn from_text(
        index: usize,
        label: impl Into<String>,
        text: JsString,
        sha1: impl Into<String>,
    ) -> Self {
        let length = text.len();
        let truncated = length > MAX_SEGMENT_CHARS;
        let text = if truncated {
            text.slice_to(MAX_SEGMENT_CHARS)
        } else {
            text
        };
        Self {
            index,
            label: label.into(),
            length,
            sha1: sha1.into(),
            text,
            truncated,
        }
    }

    /// `record()` 里的 label 规则：第 0 段是 baseline，有 instructions 时第 1 段是它，
    /// 其余按「扣掉前面固定段」后的序号命名。
    pub fn label_for(index: usize, has_instructions: bool) -> String {
        if index == 0 {
            "baseline".to_owned()
        } else if has_instructions && index == 1 {
            "instructions".to_owned()
        } else {
            format!("segment[{}]", index - usize::from(has_instructions) - 1)
        }
    }

    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("index", JsValue::from(self.index));
        object.set("label", JsValue::from(self.label.clone()));
        object.set("length", JsValue::from(self.length));
        object.set("sha1", JsValue::from(self.sha1.clone()));
        object.set("text", JsValue::String(self.text.clone()));
        if self.truncated {
            object.set("truncated", JsValue::Bool(true));
        }
        JsValue::Object(object)
    }
}

/// `prompt-trajectory.ts` 的 `PromptToolRecord`：只留长度与指纹，不留全文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptToolRecord {
    pub index: usize,
    pub name: String,
    pub description_length: usize,
    pub schema_length: usize,
    pub sha1: String,
}

impl PromptToolRecord {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("index", JsValue::from(self.index));
        object.set("name", JsValue::from(self.name.clone()));
        object.set("descriptionLength", JsValue::from(self.description_length));
        object.set("schemaLength", JsValue::from(self.schema_length));
        object.set("sha1", JsValue::from(self.sha1.clone()));
        JsValue::Object(object)
    }
}

/// `prompt-trajectory.ts` 的 `PromptTrajectoryDiff`。
///
/// 键序：`system, tools, countChanged, toolChanges?, addedTools, removedTools`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptTrajectoryDiff {
    /// 内容变化的 system 下标（只在两次条数一致时逐条比对）。
    pub system: Vec<usize>,
    pub tools: bool,
    pub count_changed: bool,
    pub tool_changes: Option<Vec<(usize, String)>>,
    pub added_tools: Vec<String>,
    pub removed_tools: Vec<String>,
}

impl PromptTrajectoryDiff {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set(
            "system",
            JsValue::Array(
                self.system
                    .iter()
                    .map(|index| JsValue::from(*index))
                    .collect(),
            ),
        );
        object.set("tools", JsValue::Bool(self.tools));
        object.set("countChanged", JsValue::Bool(self.count_changed));
        if let Some(changes) = &self.tool_changes {
            object.set(
                "toolChanges",
                JsValue::Array(
                    changes
                        .iter()
                        .map(|(index, name)| {
                            let mut change = JsObject::new();
                            change.set("index", JsValue::from(*index));
                            change.set("name", JsValue::from(name.clone()));
                            JsValue::Object(change)
                        })
                        .collect(),
                ),
            );
        }
        object.set(
            "addedTools",
            JsValue::Array(
                self.added_tools
                    .iter()
                    .map(|name| JsValue::from(name.clone()))
                    .collect(),
            ),
        );
        object.set(
            "removedTools",
            JsValue::Array(
                self.removed_tools
                    .iter()
                    .map(|name| JsValue::from(name.clone()))
                    .collect(),
            ),
        );
        JsValue::Object(object)
    }
}

/// `prompt-trajectory.ts` 的 `PromptTrajectoryEntry`：一次真正发往 provider 的请求快照。
///
/// 键序：`id, sessionId, turnId, roundId, providerId, model, protocol, createdAt,
/// promptVersion, segments, tools, diff`（`turnId` 与 `diff` 没有值时是 `null`，不是缺键）。
#[derive(Clone, Debug, PartialEq)]
pub struct PromptTrajectoryEntry {
    pub id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub round_id: String,
    pub provider_id: String,
    pub model: String,
    pub protocol: String,
    pub created_at: f64,
    pub prompt_version: PromptVersion,
    pub segments: Vec<PromptSegmentRecord>,
    pub tools: Vec<PromptToolRecord>,
    pub diff: Option<PromptTrajectoryDiff>,
}

impl PromptTrajectoryEntry {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("id", JsValue::from(self.id.clone()));
        object.set("sessionId", JsValue::from(self.session_id.clone()));
        object.set(
            "turnId",
            match &self.turn_id {
                Some(turn) => JsValue::from(turn.clone()),
                None => JsValue::Null,
            },
        );
        object.set("roundId", JsValue::from(self.round_id.clone()));
        object.set("providerId", JsValue::from(self.provider_id.clone()));
        object.set("model", JsValue::from(self.model.clone()));
        object.set("protocol", JsValue::from(self.protocol.clone()));
        object.set("createdAt", JsValue::number(self.created_at));
        object.set("promptVersion", self.prompt_version.to_json());
        object.set(
            "segments",
            JsValue::Array(
                self.segments
                    .iter()
                    .map(PromptSegmentRecord::to_json)
                    .collect(),
            ),
        );
        object.set(
            "tools",
            JsValue::Array(self.tools.iter().map(PromptToolRecord::to_json).collect()),
        );
        object.set(
            "diff",
            match &self.diff {
                Some(diff) => diff.to_json(),
                None => JsValue::Null,
            },
        );
        JsValue::Object(object)
    }
}

/// `prompt-trajectory.ts` 的 `diffOf()`：与上一条请求逐段 / 逐工具比对。
pub fn diff_between(
    previous: &PromptTrajectoryEntry,
    segments: &[PromptSegmentRecord],
    tools: &[PromptToolRecord],
) -> PromptTrajectoryDiff {
    let shared = previous.segments.len().min(segments.len());
    let system: Vec<usize> = (0..shared)
        .filter(|index| previous.segments[*index].sha1 != segments[*index].sha1)
        .collect();

    let previous_names = unique_names(previous.tools.iter().map(|tool| tool.name.as_str()));
    let next_names = unique_names(tools.iter().map(|tool| tool.name.as_str()));
    let added_tools: Vec<String> = next_names
        .iter()
        .filter(|name| !previous_names.contains(name))
        .cloned()
        .collect();
    let removed_tools: Vec<String> = previous_names
        .iter()
        .filter(|name| !next_names.contains(name))
        .cloned()
        .collect();

    let mut tool_changes: Vec<(usize, String)> = Vec::new();
    for (index, (before, after)) in previous.tools.iter().zip(tools.iter()).enumerate() {
        if before.sha1 != after.sha1 {
            tool_changes.push((index, after.name.clone()));
        }
    }

    PromptTrajectoryDiff {
        system,
        tools: !tool_changes.is_empty() || !added_tools.is_empty() || !removed_tools.is_empty(),
        count_changed: previous.segments.len() != segments.len(),
        tool_changes: (!tool_changes.is_empty()).then_some(tool_changes),
        added_tools,
        removed_tools,
    }
}

/// `[...new Set(names)]`：去重但保留首次出现的顺序（diff 里的 added / removed 依赖它）。
fn unique_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    for name in names {
        if !unique.iter().any(|existing| existing.as_str() == name) {
            unique.push(name.to_owned());
        }
    }
    unique
}

struct RingState {
    session_id: Option<String>,
    trace_id: Option<String>,
    spans: VecDeque<TraceSpan>,
    prompts: HashMap<String, VecDeque<PromptTrajectoryEntry>>,
    prompt_version: PromptVersion,
    span_seq: u64,
}

/// 诊断环形缓冲：一个进程一份，对应 Node 的 `runtime.traceRecorder` + `promptTrajectory`。
///
/// Node 里这两者挂在 `AgentRuntime` 上（前台 runtime 一份，后台 runtime 各一份）；
/// Rust 侧没有后台 runtime，所以只有一份，`/diagnostics/*` 的 `session` 参数因此不参与选路
/// （Node 对未知 session 也是回落到前台 runtime）。
pub struct TraceRing {
    state: Mutex<RingState>,
}

impl TraceRing {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RingState {
                session_id: None,
                trace_id: None,
                spans: VecDeque::new(),
                prompts: HashMap::new(),
                prompt_version: PromptVersion::default(),
                span_seq: 0,
            }),
        }
    }

    /// 锁中毒时取回内部值：诊断缓冲不该因为某个 panic 让其余请求全 500。
    fn state(&self) -> MutexGuard<'_, RingState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `runtime.current?.id`；没有活动会话时 `None`（`/diagnostics/prompt` 回 `entries: []`）。
    pub fn current_session_id(&self) -> Option<String> {
        self.state().session_id.clone()
    }

    /// `session.traceId`；没有活动会话时 `None`（JSON 里是 `null`）。
    pub fn trace_id(&self) -> Option<String> {
        self.state().trace_id.clone()
    }

    /// 会话切换 / 新建时调用：Node 的 `runtime.current = session` 同时带出 `id` 与 `traceId`。
    pub fn begin_session(&self, session_id: impl Into<String>, trace_id: impl Into<String>) {
        let mut state = self.state();
        state.session_id = Some(session_id.into());
        state.trace_id = Some(trace_id.into());
    }

    /// 会话关闭 / 切走且没有新的活动会话：两个 getter 都回空。
    pub fn end_session(&self) {
        let mut state = self.state();
        state.session_id = None;
        state.trace_id = None;
    }

    /// `runtime.promptVersion`：当前生效的提示词指纹。
    pub fn prompt_version(&self) -> PromptVersion {
        self.state().prompt_version.clone()
    }

    pub fn set_prompt_version(&self, version: PromptVersion) {
        self.state().prompt_version = version;
    }

    /// `traceRecorder.startSpan()`：用系统时钟开一条 span。
    pub fn start_span(&self, input: SpanStart) -> ActiveTraceSpan {
        self.start_span_at(input, now_ms())
    }

    /// 同上，时钟由调用方给（回合里已经有 `now_ms()`，测试也走这条）。
    pub fn start_span_at(&self, input: SpanStart, started_at: f64) -> ActiveTraceSpan {
        let mut state = self.state();
        state.span_seq = state.span_seq.wrapping_add(1);
        ActiveTraceSpan {
            trace_id: input.trace_id,
            span_id: next_span_id(state.span_seq),
            parent_span_id: input.parent_span_id,
            kind: input.kind,
            name: input.name,
            started_at,
            attributes: input.attributes,
        }
    }

    /// `traceRecorder.endSpan()`：收尾并入环。
    pub fn end_span(&self, active: ActiveTraceSpan, result: SpanEnd) -> TraceSpan {
        self.end_span_at(active, result, now_ms())
    }

    pub fn end_span_at(
        &self,
        active: ActiveTraceSpan,
        result: SpanEnd,
        ended_at: f64,
    ) -> TraceSpan {
        let span = active.finish(result, ended_at);
        self.record_span(span.clone());
        span
    }

    /// 直接入环（已经收尾的 span，比如从别的线程回传）。
    pub fn record_span(&self, span: TraceSpan) {
        let mut state = self.state();
        state.spans.push_back(span);
        if state.spans.len() > TRACE_SPAN_CAPACITY {
            state.spans.pop_front();
        }
    }

    pub fn span_count(&self) -> usize {
        self.state().spans.len()
    }

    /// `traceRecorder.list(limit)`：最近 limit 条，旧 → 新。
    ///
    /// `limit <= 0` 回空数组（Node 是 `slice(len - limit)`，负 limit 同样取到末尾之后）。
    pub fn list_spans(&self, limit: i64) -> Vec<TraceSpan> {
        let state = self.state();
        let start = if limit <= 0 {
            state.spans.len()
        } else {
            state.spans.len().saturating_sub(limit as usize)
        };
        state.spans.iter().skip(start).cloned().collect()
    }

    /// `traceRecorder.summary()`：对全量 span 聚合，`byKind` 按首次出现排序。
    pub fn summary(&self) -> TraceSummary {
        let state = self.state();
        let mut errors = 0_usize;
        let mut aborted = 0_usize;
        let mut max_ms = 0.0_f64;
        let mut total_ms = 0.0_f64;
        let mut by_kind: Vec<(TraceSpanKind, usize)> = Vec::new();
        for span in &state.spans {
            if let Some(entry) = by_kind.iter_mut().find(|(kind, _)| *kind == span.kind) {
                entry.1 += 1;
            } else {
                by_kind.push((span.kind, 1));
            }
            if span.status == TraceSpanStatus::Error {
                errors += 1;
            }
            if span.status == TraceSpanStatus::Aborted {
                aborted += 1;
            }
            if span.duration_ms > max_ms {
                max_ms = span.duration_ms;
            }
            total_ms += span.duration_ms;
        }
        let total = state.spans.len();
        TraceSummary {
            total,
            errors,
            aborted,
            average_ms: if total == 0 {
                0.0
            } else {
                js_round(total_ms / total as f64)
            },
            max_ms,
            by_kind,
        }
    }

    /// `promptTrajectory.record()`：算 diff、入桶、按会话淘汰最旧一条，返回存下来的条目。
    pub fn record_prompt(&self, mut entry: PromptTrajectoryEntry) -> PromptTrajectoryEntry {
        let mut state = self.state();
        let previous = state
            .prompts
            .get(&entry.session_id)
            .and_then(|bucket| bucket.back())
            .cloned();
        entry.diff = previous
            .as_ref()
            .map(|previous| diff_between(previous, &entry.segments, &entry.tools));
        let bucket = state.prompts.entry(entry.session_id.clone()).or_default();
        bucket.push_back(entry.clone());
        if bucket.len() > PROMPT_TRAJECTORY_CAPACITY {
            bucket.pop_front();
        }
        entry
    }

    /// `promptTrajectory.list(sessionId, limit)`：旧 → 新；没有活动会话时回空。
    pub fn list_prompt(&self, limit: i64) -> Vec<PromptTrajectoryEntry> {
        let state = self.state();
        let Some(session_id) = state.session_id.as_deref() else {
            return Vec::new();
        };
        let Some(bucket) = state.prompts.get(session_id) else {
            return Vec::new();
        };
        // Node：`slice(Math.max(0, len - Math.max(1, limit)))`
        let keep = limit.max(1) as usize;
        let start = bucket.len().saturating_sub(keep);
        bucket.iter().skip(start).cloned().collect()
    }

    pub fn prompt_count(&self, session_id: &str) -> usize {
        self.state()
            .prompts
            .get(session_id)
            .map_or(0, VecDeque::len)
    }
}

impl Default for TraceRing {
    fn default() -> Self {
        Self::new()
    }
}

/// `Date.now()`：整数毫秒（Node 的时钟本来就是整数）。
fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as f64)
        .unwrap_or(0.0)
}

/// `Math.round`：Rust 的 `f64::round` 对负的半值远离零，JS 是向 +∞ 取整（`-0.5` → `-0`），
/// 这里统一用 `floor(x + 0.5)`——除了 `-0` 的符号，两者在实数范围内一致。
fn js_round(value: f64) -> f64 {
    if value.is_finite() {
        (value + 0.5).floor()
    } else {
        value
    }
}

/// `String(error).slice(0, 300)`：按 UTF-16 码元截断，可能劈开代理对——`JsString` 装得下。
fn truncate_error_message(message: &str) -> JsString {
    JsString::from(message).slice_to(ERROR_MESSAGE_MAX)
}

/// `{ ...active.attributes, ...result.attributes }`：覆盖已有键时保留原位置。
fn merge_attributes(active: Option<JsObject>, result: Option<JsObject>) -> Option<JsObject> {
    match (active, result) {
        (None, None) => None,
        (Some(active), None) => Some(active),
        (None, Some(result)) => Some(result),
        (Some(mut merged), Some(result)) => {
            for (key, value) in result.iter() {
                merged.set(key, value.clone());
            }
            Some(merged)
        }
    }
}

/// `randomUUID().slice(0, 12)` 的形状：8 位十六进制 + `-` + 3 位十六进制。
///
/// 只求进程内唯一（span id 不出现在跨进程契约里），所以用时钟纳秒与计数器混合，
/// 不引 uuid 依赖。
fn next_span_id(sequence: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ sequence.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!(
        "{:08x}-{:03x}",
        (mixed >> 24) as u32,
        (mixed & 0x0FFF) as u16
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(
        kind: TraceSpanKind,
        name: &str,
        started_at: f64,
        duration_ms: f64,
        status: TraceSpanStatus,
    ) -> TraceSpan {
        TraceSpan {
            trace_id: "trace".to_owned(),
            span_id: "abcd1234-000".to_owned(),
            parent_span_id: None,
            kind,
            name: name.to_owned(),
            started_at,
            ended_at: started_at + duration_ms,
            duration_ms,
            status,
            attributes: None,
            error: None,
        }
    }

    fn prompt_entry(
        id: &str,
        session_id: &str,
        system_sha: &str,
        tool_sha: &str,
    ) -> PromptTrajectoryEntry {
        PromptTrajectoryEntry {
            id: id.to_owned(),
            session_id: session_id.to_owned(),
            turn_id: None,
            round_id: "round".to_owned(),
            provider_id: "p".to_owned(),
            model: "m".to_owned(),
            protocol: "openai-chat-completions".to_owned(),
            created_at: 1_700_000_000_000.0,
            prompt_version: PromptVersion {
                baseline: "base".to_owned(),
                instructions: None,
                segments: Vec::new(),
            },
            segments: vec![PromptSegmentRecord::from_text(
                0,
                "baseline",
                JsString::from("sys"),
                system_sha,
            )],
            tools: vec![PromptToolRecord {
                index: 0,
                name: "read_file".to_owned(),
                description_length: 3,
                schema_length: 2,
                sha1: tool_sha.to_owned(),
            }],
            diff: None,
        }
    }

    #[test]
    fn trace_limit_follows_the_node_clamp() {
        // Number(null) === 0：不带参数落到 1，而不是 100
        assert_eq!(clamp_trace_limit(0.0), 1);
        assert_eq!(clamp_trace_limit(-5.0), 1);
        assert_eq!(clamp_trace_limit(501.0), 500);
        assert_eq!(clamp_trace_limit(500.9), 500);
        assert_eq!(clamp_trace_limit(2.9), 2);
        // 非有限数才是默认值
        assert_eq!(clamp_trace_limit(f64::NAN), 100);
        assert_eq!(clamp_trace_limit(f64::INFINITY), 100);
        assert_eq!(clamp_trace_limit(f64::NEG_INFINITY), 100);
    }

    #[test]
    fn prompt_limit_follows_the_node_clamp() {
        assert_eq!(clamp_prompt_limit(0.0), 1);
        assert_eq!(clamp_prompt_limit(-1.0), 1);
        assert_eq!(clamp_prompt_limit(50.1), 50);
        assert_eq!(clamp_prompt_limit(2.7), 2);
        assert_eq!(clamp_prompt_limit(f64::NAN), 20);
        assert_eq!(clamp_prompt_limit(f64::INFINITY), 20);
    }

    #[test]
    fn span_ring_evicts_the_oldest_past_capacity() {
        let ring = TraceRing::new();
        for index in 0..(TRACE_SPAN_CAPACITY + 2) {
            ring.record_span(span(
                TraceSpanKind::Tool,
                &format!("span-{index}"),
                index as f64,
                1.0,
                TraceSpanStatus::Ok,
            ));
        }
        assert_eq!(ring.span_count(), TRACE_SPAN_CAPACITY);
        let spans = ring.list_spans(TRACE_SPAN_CAPACITY as i64);
        assert_eq!(spans.first().unwrap().name, "span-2");
        assert_eq!(spans.last().unwrap().name, "span-501");
    }

    #[test]
    fn list_spans_returns_the_tail_oldest_first() {
        let ring = TraceRing::new();
        for index in 0..5 {
            ring.record_span(span(
                TraceSpanKind::Llm,
                &format!("span-{index}"),
                0.0,
                1.0,
                TraceSpanStatus::Ok,
            ));
        }
        let spans = ring.list_spans(2);
        let names: Vec<&str> = spans.iter().map(|span| span.name.as_str()).collect();
        assert_eq!(names, ["span-3", "span-4"]);
        // limit 大于总数：整段
        assert_eq!(ring.list_spans(50).len(), 5);
        // limit 0 / 负数：空数组（Node 的 slice(len) / slice(len + n)）
        assert!(ring.list_spans(0).is_empty());
        assert!(ring.list_spans(-3).is_empty());
    }

    #[test]
    fn summary_aggregates_every_span_not_just_the_tail() {
        let ring = TraceRing::new();
        ring.record_span(span(
            TraceSpanKind::Tool,
            "a",
            0.0,
            10.0,
            TraceSpanStatus::Ok,
        ));
        ring.record_span(span(
            TraceSpanKind::Llm,
            "b",
            0.0,
            41.0,
            TraceSpanStatus::Error,
        ));
        ring.record_span(span(
            TraceSpanKind::Tool,
            "c",
            0.0,
            9.0,
            TraceSpanStatus::Aborted,
        ));
        let summary = ring.summary();
        assert_eq!(summary.total, 3);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.aborted, 1);
        // Math.round((10 + 41 + 9) / 3) = 20
        assert_eq!(summary.average_ms, 20.0);
        assert_eq!(summary.max_ms, 41.0);
        // 首次出现顺序：tool 在前，llm 在后（不是字母序）
        assert_eq!(
            summary.by_kind,
            vec![(TraceSpanKind::Tool, 2), (TraceSpanKind::Llm, 1)]
        );
    }

    #[test]
    fn empty_summary_is_all_zero_with_an_empty_by_kind() {
        let summary = TraceRing::new().summary();
        assert_eq!(summary.total, 0);
        assert_eq!(summary.average_ms, 0.0);
        assert_eq!(summary.max_ms, 0.0);
        assert!(summary.by_kind.is_empty());
        assert_eq!(
            summary.to_json().stringify().unwrap(),
            r#"{"total":0,"errors":0,"aborted":0,"averageMs":0,"maxMs":0,"byKind":{}}"#
        );
    }

    #[test]
    fn end_span_defaults_status_truncates_error_and_merges_attributes() {
        let ring = TraceRing::new();
        let mut attributes = JsObject::new();
        attributes.set("tool", JsValue::from("read_file"));
        attributes.set("callId", JsValue::from("c1"));
        let active = ring.start_span_at(
            SpanStart::new("trace", TraceSpanKind::Tool, "read_file").with_attributes(attributes),
            1_000.0,
        );
        let mut extra = JsObject::new();
        extra.set("callId", JsValue::from("c1"));
        extra.set("ok", JsValue::Bool(true));
        let span = ring.end_span_at(
            active,
            SpanEnd::new().error("x".repeat(400)).attributes(extra),
            1_007.0,
        );
        // 400 个 ASCII 字符截到 300
        assert_eq!(span.error.as_ref().unwrap().len(), ERROR_MESSAGE_MAX);
        // 没给 status：有错误文本就是 error
        assert_eq!(span.status, TraceSpanStatus::Error);
        assert_eq!(span.duration_ms, 7.0);
        let json = span.to_json().stringify().unwrap();
        assert!(json.contains(r#""error":"xxxx"#));
        // 覆盖已有键保留原位置：tool, callId, ok
        let attributes = span.attributes.unwrap();
        let keys: Vec<&str> = attributes.keys().collect();
        assert_eq!(keys, ["tool", "callId", "ok"]);
    }

    #[test]
    fn empty_error_message_is_not_an_error_and_omits_the_key() {
        let ring = TraceRing::new();
        let active = ring.start_span_at(SpanStart::new("t", TraceSpanKind::Llm, "llm"), 1.0);
        let span = ring.end_span_at(active, SpanEnd::new().error(""), 2.0);
        assert_eq!(span.status, TraceSpanStatus::Ok);
        assert!(span.error.is_none());
        assert!(!span.to_json().stringify().unwrap().contains("error"));
    }

    #[test]
    fn span_json_key_order_matches_node() {
        let ring = TraceRing::new();
        let mut input_attributes = JsObject::new();
        input_attributes.set("roundId", JsValue::from("r1"));
        let active = ring.start_span_at(
            SpanStart::new("trace-1", TraceSpanKind::Turn, "turn")
                .with_parent("parent-1")
                .with_attributes(input_attributes),
            1_700_000_000_000.0,
        );
        let span = ring.end_span_at(active, SpanEnd::new(), 1_700_000_000_042.0);
        let expected = format!(
            r#"{{"traceId":"trace-1","spanId":"{}","parentSpanId":"parent-1","kind":"turn","name":"turn","startedAt":1700000000000,"endedAt":1700000000042,"durationMs":42,"status":"ok","attributes":{{"roundId":"r1"}}}}"#,
            span.span_id
        );
        assert_eq!(span.to_json().stringify().unwrap(), expected);
        // 与 Node 的 randomUUID().slice(0, 12) 同形：8 位 + '-' + 3 位
        assert_eq!(span.span_id.len(), 12);
        assert_eq!(span.span_id.as_bytes()[8], b'-');
    }

    #[test]
    fn prompt_ring_keeps_twenty_entries_per_session() {
        let ring = TraceRing::new();
        ring.begin_session("s1", "trace-1");
        for index in 0..(PROMPT_TRAJECTORY_CAPACITY + 1) {
            let entry =
                ring.record_prompt(prompt_entry(&format!("e{index}"), "s1", "sha-a", "tool-a"));
            // 第一条没有「上一条」可比，diff 为 null
            assert_eq!(entry.diff.is_some(), index > 0);
        }
        assert_eq!(ring.prompt_count("s1"), PROMPT_TRAJECTORY_CAPACITY);
        let entries = ring.list_prompt(50);
        assert_eq!(entries.len(), PROMPT_TRAJECTORY_CAPACITY);
        assert_eq!(entries.first().unwrap().id, "e1");
        assert_eq!(entries.last().unwrap().id, "e20");
    }

    #[test]
    fn prompt_list_needs_an_active_session_and_unseen_sessions_are_empty() {
        let ring = TraceRing::new();
        ring.record_prompt(prompt_entry("e1", "s1", "a", "b"));
        // 没有活动会话：Node 的 `sessionId ? list : []`
        assert!(ring.list_prompt(20).is_empty());
        ring.begin_session("s2", "trace-2");
        assert!(ring.list_prompt(20).is_empty());
        ring.begin_session("s1", "trace-1");
        assert_eq!(ring.list_prompt(20).len(), 1);
        // limit 0 在 Node 的 list 内部是 Math.max(1, 0) = 1
        assert_eq!(ring.list_prompt(0).len(), 1);
    }

    #[test]
    fn prompt_diff_reports_system_tools_and_count_changes() {
        let ring = TraceRing::new();
        ring.begin_session("s1", "trace-1");
        ring.record_prompt(prompt_entry("e1", "s1", "sha-a", "tool-a"));
        let mut next = prompt_entry("e2", "s1", "sha-b", "tool-b");
        next.segments.push(PromptSegmentRecord::from_text(
            1,
            "instructions",
            JsString::from("extra"),
            "sha-c",
        ));
        next.tools.push(PromptToolRecord {
            index: 1,
            name: "write_file".to_owned(),
            description_length: 0,
            schema_length: 0,
            sha1: "tool-c".to_owned(),
        });
        let recorded = ring.record_prompt(next);
        let diff = recorded.diff.clone().unwrap();
        assert_eq!(diff.system, vec![0]);
        assert!(diff.tools);
        assert!(diff.count_changed);
        assert_eq!(diff.tool_changes, Some(vec![(0, "read_file".to_owned())]));
        assert_eq!(diff.added_tools, vec!["write_file".to_owned()]);
        assert!(diff.removed_tools.is_empty());

        // 与上一条完全一致：tools=false、toolChanges 缺键
        let mut same = prompt_entry("e3", "s1", "sha-b", "tool-b");
        same.segments.push(PromptSegmentRecord::from_text(
            1,
            "instructions",
            JsString::from("extra"),
            "sha-c",
        ));
        same.tools.push(PromptToolRecord {
            index: 1,
            name: "write_file".to_owned(),
            description_length: 0,
            schema_length: 0,
            sha1: "tool-c".to_owned(),
        });
        let recorded = ring.record_prompt(same);
        assert!(!recorded.diff.clone().unwrap().tools);
        assert!(recorded.diff.clone().unwrap().tool_changes.is_none());
        // 去掉一个工具：removedTools 按上一版顺序
        let mut fewer = prompt_entry("e4", "s1", "sha-b", "tool-b");
        fewer.tools.clear();
        let recorded = ring.record_prompt(fewer);
        let diff = recorded.diff.clone().unwrap();
        assert_eq!(
            diff.removed_tools,
            vec!["read_file".to_owned(), "write_file".to_owned()]
        );
        assert!(diff.added_tools.is_empty());
        assert!(diff.tools);
    }

    #[test]
    fn prompt_json_key_order_matches_node() {
        let ring = TraceRing::new();
        ring.begin_session("s1", "trace-1");
        let mut entry = prompt_entry("e1", "s1", "aaaa", "bbbb");
        entry.prompt_version = PromptVersion {
            baseline: "base".to_owned(),
            instructions: Some("inst".to_owned()),
            segments: vec!["seg".to_owned()],
        };
        let entry = ring.record_prompt(entry);
        let expected = concat!(
            r#"{"id":"e1","sessionId":"s1","turnId":null,"roundId":"round","providerId":"p","#,
            r#""model":"m","protocol":"openai-chat-completions","createdAt":1700000000000,"#,
            r#""promptVersion":{"baseline":"base","instructions":"inst","segments":["seg"]},"#,
            r#""segments":[{"index":0,"label":"baseline","length":3,"sha1":"aaaa","text":"sys"}],"#,
            r#""tools":[{"index":0,"name":"read_file","descriptionLength":3,"schemaLength":2,"sha1":"bbbb"}],"#,
            r#""diff":null}"#
        );
        assert_eq!(entry.to_json().stringify().unwrap(), expected);
    }

    #[test]
    fn segment_truncation_counts_code_units_and_sets_the_flag() {
        let text = "中".repeat(MAX_SEGMENT_CHARS + 1);
        let segment = PromptSegmentRecord::from_text(0, "baseline", JsString::from(text), "sha");
        assert_eq!(segment.length, MAX_SEGMENT_CHARS + 1);
        assert_eq!(segment.text.len(), MAX_SEGMENT_CHARS);
        assert!(segment.truncated);
        let json = segment.to_json().stringify().unwrap();
        assert!(json.ends_with(r#","truncated":true}"#));

        // 未截断时不带 truncated 键
        let short = PromptSegmentRecord::from_text(0, "baseline", JsString::from("ab"), "sha");
        assert!(!short.truncated);
        assert!(!short.to_json().stringify().unwrap().contains("truncated"));
    }

    #[test]
    fn segment_labels_follow_the_assembly_order() {
        assert_eq!(PromptSegmentRecord::label_for(0, false), "baseline");
        assert_eq!(PromptSegmentRecord::label_for(1, false), "segment[0]");
        assert_eq!(PromptSegmentRecord::label_for(1, true), "instructions");
        assert_eq!(PromptSegmentRecord::label_for(2, true), "segment[0]");
        assert_eq!(PromptSegmentRecord::label_for(3, true), "segment[1]");
    }

    #[test]
    fn trace_id_is_null_without_a_session_and_set_after_begin_session() {
        let ring = TraceRing::new();
        assert_eq!(ring.trace_id(), None);
        assert_eq!(ring.current_session_id(), None);
        ring.begin_session("s1", "trace-1");
        assert_eq!(ring.trace_id().as_deref(), Some("trace-1"));
        ring.end_session();
        assert_eq!(ring.trace_id(), None);
    }

    #[test]
    fn summary_json_key_order_matches_node() {
        let ring = TraceRing::new();
        ring.record_span(span(
            TraceSpanKind::Approval,
            "a",
            0.0,
            4.0,
            TraceSpanStatus::Aborted,
        ));
        assert_eq!(
            ring.summary().to_json().stringify().unwrap(),
            r#"{"total":1,"errors":0,"aborted":1,"averageMs":4,"maxMs":4,"byKind":{"approval":1}}"#
        );
    }
}
