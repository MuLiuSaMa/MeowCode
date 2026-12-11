//! 回合内的事件构造。
//!
//! 每个函数对应 `runtime.ts` 的一个 emit 点，字段顺序由 `meow-events` 的变体结构体钉死
//! （= 真实 emit 点的键序，不是 `types.ts` 的声明顺序）。这里只做「取值 + 组装」，
//! 不做节流、不去重——那些属于 [`crate::turn`] 的循环逻辑。

use meow_events::{
    ApprovalRequired, AssistantDelta, CacheState, CheckpointCreated, EventPayload, MeowEvent,
    MessageComplete, MessageStart, ToolCallProgress, ToolFinished, ToolOutput, ToolStarted,
    TurnComplete, TurnStatus, TurnUsageTotals, Usage, UsageSource,
};
use meow_protocol::TokenUsage;
use serde_json::Value;

fn event(payload: EventPayload) -> MeowEvent {
    MeowEvent::new(payload)
}

/// `message_start`（`runtime.ts:3820`）。
pub fn message_start(session_id: &str, text: &str, queued_id: Option<&str>) -> MeowEvent {
    event(EventPayload::MessageStart(MessageStart {
        session_id: session_id.to_owned(),
        queued_id: queued_id.map(str::to_owned),
        text: Some(text.to_owned()),
    }))
}

/// `checkpoint_created`（`runtime.ts:3826`）。
pub fn checkpoint_created(
    session_id: &str,
    checkpoint_id: &str,
    turn_id: &str,
    has_snapshot: bool,
    label: Option<&str>,
) -> MeowEvent {
    event(EventPayload::CheckpointCreated(CheckpointCreated {
        session_id: session_id.to_owned(),
        checkpoint_id: checkpoint_id.to_owned(),
        turn_id: turn_id.to_owned(),
        has_snapshot,
        label: label.map(str::to_owned),
    }))
}

/// `assistant_delta`（`runtime.ts:3830` / 流式回调）。
pub fn assistant_delta(session_id: &str, delta: &str) -> MeowEvent {
    event(EventPayload::AssistantDelta(AssistantDelta {
        session_id: session_id.to_owned(),
        delta: delta.to_owned(),
        thinking_ms: None,
    }))
}

/// `tool_call_progress`（`runtime.ts:4958`）：`path` 在 `chars` 之前。
pub fn tool_call_progress(
    session_id: &str,
    count: u64,
    tool: Option<&str>,
    names: Option<Vec<String>>,
    path: Option<&str>,
    chars: Option<u64>,
) -> MeowEvent {
    event(EventPayload::ToolCallProgress(ToolCallProgress {
        session_id: session_id.to_owned(),
        count: meow_events::JsNumber::from(count),
        tool: tool.map(str::to_owned),
        names,
        path: path.map(str::to_owned),
        chars: chars.map(meow_events::JsNumber::from),
    }))
}

/// 流中实时用量（`emitUsageSample`）：`{ type, sessionId, roundId, source, ...usage }`。
pub fn usage_live(session_id: &str, round_id: &str, usage: &TokenUsage) -> MeowEvent {
    event(EventPayload::Usage(Usage {
        session_id: session_id.to_owned(),
        round_id: round_id.to_owned(),
        r#final: None,
        retracted: None,
        source: Some(UsageSource::Chat),
        model: None,
        input_tokens: usage
            .input_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        uncached_input_tokens: usage
            .uncached_input_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        output_tokens: usage
            .output_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        cache_read_tokens: usage
            .cache_read_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        cache_write_tokens: usage
            .cache_write_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        cache_state: None,
        cache_reason: None,
    }))
}

/// 最终用量（`recordUsage` 之后的 `runtime.ts:5265`）。
#[allow(clippy::too_many_arguments)]
pub fn usage_final(
    session_id: &str,
    round_id: &str,
    model: &str,
    usage: &TokenUsage,
    cache_state: Option<CacheState>,
    cache_reason: Option<&str>,
) -> MeowEvent {
    event(EventPayload::Usage(Usage {
        session_id: session_id.to_owned(),
        round_id: round_id.to_owned(),
        r#final: Some(true),
        retracted: None,
        source: Some(UsageSource::Chat),
        model: Some(model.to_owned()),
        input_tokens: usage
            .input_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        uncached_input_tokens: None,
        output_tokens: usage
            .output_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        cache_read_tokens: usage
            .cache_read_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        cache_write_tokens: usage
            .cache_write_tokens
            .map(|value| meow_events::JsNumber::from(value as f64)),
        cache_state,
        cache_reason: cache_reason.map(str::to_owned),
    }))
}

/// 审批弹窗（`registerApproval`）：`type` 之后直接是 `PendingApproval` 的字段。
#[allow(clippy::too_many_arguments)]
pub fn approval_required(
    call_id: &str,
    session_id: &str,
    workspace: Option<&str>,
    tool: &str,
    input: Value,
    diff: Option<&str>,
) -> MeowEvent {
    event(EventPayload::ApprovalRequired(ApprovalRequired {
        call_id: call_id.to_owned(),
        session_id: session_id.to_owned(),
        workspace: workspace.map(str::to_owned),
        parent_session_id: None,
        agent_id: None,
        agent_description: None,
        tool: tool.to_owned(),
        input: input.into(),
        diff: diff.map(str::to_owned),
        risk: None,
        stale: None,
        kind: None,
        command: None,
        hook_event: None,
        matcher: None,
        source: None,
        hook_reason: None,
        sandbox_escape: None,
    }))
}

/// `plan_updated`（`runtime.ts:9026`）：清单落盘后广播（空清单也发）。
pub fn plan_updated(
    session_id: &str,
    steps: Vec<meow_events::PlanStep>,
    explanation: Option<String>,
) -> MeowEvent {
    event(EventPayload::PlanUpdated(meow_events::PlanUpdated {
        session_id: session_id.to_owned(),
        steps,
        explanation,
    }))
}

/// `ask_user` 问题卡片（`runtime.ts:2785`）：回合挂起，等 `/session/answer` 或中止。
///
/// `questions` 已经过 `normalizeAskQuestions` 归一化（纯文本选项 + 等长描述）。
pub fn ask_user(
    session_id: &str,
    call_id: &str,
    questions: Vec<meow_events::AskUserQuestion>,
) -> MeowEvent {
    event(EventPayload::AskUser(meow_events::AskUser {
        session_id: session_id.to_owned(),
        call_id: call_id.to_owned(),
        questions,
    }))
}

/// `tool_started`（`runtime.ts:5383`）。
pub fn tool_started(session_id: &str, call_id: &str, tool: &str, input: Value) -> MeowEvent {
    event(EventPayload::ToolStarted(ToolStarted {
        session_id: session_id.to_owned(),
        call_id: call_id.to_owned(),
        tool: tool.to_owned(),
        input: input.into(),
    }))
}

/// `reconnect`（`agent-loop.ts:203-210` 的 `onReconnect`）：断流重连的三态。
pub fn reconnect(
    session_id: &str,
    phase: meow_events::ReconnectPhase,
    attempt: f64,
    max_attempts: f64,
    delay_ms: Option<f64>,
    reason: Option<&str>,
) -> MeowEvent {
    event(meow_events::EventPayload::Reconnect(
        meow_events::Reconnect {
            session_id: session_id.to_owned(),
            phase,
            attempt: meow_events::JsNumber::from(attempt),
            max_attempts: meow_events::JsNumber::from(max_attempts),
            delay_ms: delay_ms.map(meow_events::JsNumber::from),
            reason: reason.map(str::to_owned),
        },
    ))
}

/// `tool_output`（`runtime.ts:5768`）。
pub fn tool_output(session_id: &str, call_id: &str, output: &str, truncated: bool) -> MeowEvent {
    event(EventPayload::ToolOutput(ToolOutput {
        session_id: session_id.to_owned(),
        call_id: call_id.to_owned(),
        output: output.to_owned(),
        truncated,
        spilled: None,
        images: None,
        videos: None,
    }))
}

/// 带附件的 `tool_output`：图片 / 视频引用是工具结果的可见部分（截图、`show_video`），
/// 只发文本会让界面与模型都看不见它们（Node 的 `runtime.ts:5989` 一并带上）。
pub fn tool_output_with(
    session_id: &str,
    call_id: &str,
    output: &str,
    truncated: bool,
    images: Vec<meow_events::ToolImage>,
    videos: Vec<meow_events::ToolVideoRef>,
) -> MeowEvent {
    event(EventPayload::ToolOutput(ToolOutput {
        session_id: session_id.to_owned(),
        call_id: call_id.to_owned(),
        output: output.to_owned(),
        truncated,
        spilled: None,
        images: (!images.is_empty()).then_some(images),
        videos: (!videos.is_empty()).then_some(videos),
    }))
}

/// `tool_finished`（`runtime.ts:5787`）。
pub fn tool_finished(session_id: &str, call_id: &str, ok: bool) -> MeowEvent {
    event(EventPayload::ToolFinished(ToolFinished {
        session_id: session_id.to_owned(),
        call_id: call_id.to_owned(),
        ok,
    }))
}

/// `message_complete`（`assistant-loop` 收尾）。
pub fn message_complete(session_id: &str, text: &str) -> MeowEvent {
    event(EventPayload::MessageComplete(MessageComplete {
        session_id: session_id.to_owned(),
        text: text.to_owned(),
        reasoning: None,
        thinking_ms: None,
    }))
}

/// `turn_complete`（`runtime.ts:4017`）：`durationMs` / `endedAt` / `turnUsage` 在 `files` 之前。
#[allow(clippy::too_many_arguments)]
pub fn turn_complete(
    session_id: &str,
    status: TurnStatus,
    turn_id: &str,
    duration_ms: f64,
    ended_at: &str,
    turn_usage: Option<TurnUsageTotals>,
    files: Option<Vec<meow_events::TurnFileChangeStat>>,
    checkpoint_id: Option<&str>,
    can_rewind: bool,
) -> MeowEvent {
    event(EventPayload::TurnComplete(TurnComplete {
        session_id: session_id.to_owned(),
        status: Some(status),
        turn_id: Some(turn_id.to_owned()),
        duration_ms: Some(meow_events::JsNumber::from(duration_ms)),
        ended_at: Some(ended_at.to_owned()),
        turn_usage,
        files,
        checkpoint_id: checkpoint_id.map(str::to_owned),
        can_rewind: checkpoint_id.map(|_| can_rewind),
    }))
}
