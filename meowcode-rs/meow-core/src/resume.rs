//! 未完成回合的恢复（对齐 `src/agent/session-recovery.ts` 的 `recoverSession`）。
//!
//! 进程被杀 / 重开会话时，磁盘上可能留下一个只有 `turn_start`、没有 `turn_end` 的回合，以及
//! 半截 assistant 文本、未决审批、孤儿 tool 调用、未闭合的压缩。这里按 Node 的口径逐条收尾：
//!
//! - **判定「上次未完成」**：`turn_start` 的 `turnId` 不在任何 `turn_end` 里（[`open_turns`]）；
//! - **补 user 消息**：只有 `turn_start` 之后一条消息都没有时才补，文本取 `turn.text`，缺失时
//!   回落到 `queueId` 指向的 `queued_prompt`（append-only 不能把 user 插回已有消息之前）；
//! - **未决审批按拒绝结算**（`reason: "restored_denied"`），避免恢复后出现幽灵弹窗；
//! - **补 tool 配对**：assistant 声明了 `tool_calls` 但没有对应 `tool` 结果的，逐条补一条
//!   `Tool call not executed: …`（同一 callId 只补一次）；
//! - **半截回答转正**：`.partial/<会话 id>.json` 属于这个回合、正文或思考非空、且没有同内容的
//!   assistant 条目（`finalizePartial` 写完消息、删文件前被杀就会重复）时补成 assistant 消息；
//! - **写 `turn_end(interrupted)`**，最后追加一条 `recovery` 记录 `actions`（幂等：第二次加载
//!   已经没有开着的回合，不写任何东西）；
//! - **关闭未完成的压缩**：区间里已有 `compaction_summary` 视为完成，否则标记中断；
//! - **悬挂 user**：没有任何开着的回合、但最后一条是 user 消息时，用 `recovered-<uuid8>` 补
//!   `turn_end`（旧写入顺序在 user 之后、`turn_start` 之前崩溃）；
//! - **用量记账**：返回最后一个压缩点之后的主对话 `usage`（[`last_chat_usage`]）与
//!   「inputTokens + 它覆盖到的有效消息数」锚点（[`last_chat_usage_anchor`]，压缩过的会话为
//!   `None`，交给下一次请求重新锚定）。
//!
//! # 为什么带 `ids`
//!
//! 悬挂 user 分支的 turnId 是 `recovered-${randomUUID().slice(0, 8)}`——它不经过条目的
//! `newEntryId()`，所以调用方要把同一串 uuid 源传进来；契约测试按录制顺序回放，
//! 生产路径用 [`meow_session::RandomIds`]。
//!
//! # 逐字节对齐
//!
//! 写入全部走 [`SessionStore`] 的 `append_*`（键序 = Node 对象字面量的键序），id / 时间戳来自
//! 注入的 `StoreEnv`。契约在 `fixtures/resume/`（`node scripts/rust-resume-contract.mjs record`），
//! 比对恢复前后的整份会话文件字节、partial 的存亡与恢复后的内存状态（[`RecoveryResult`]）。

use meow_context::js::trim_js;
use meow_session::env::IdSource;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_session::{SessionError, SessionStore};

/// `RecoveryResult.lastUsageAnchor`。
#[derive(Debug, Clone, PartialEq)]
pub struct UsageAnchor {
    pub input_tokens: f64,
    pub message_count: usize,
}

/// `recoverSession` 的返回值：恢复后的内存状态（`session-recovery.ts` 的 `RecoveryResult`）。
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryResult {
    pub recovered: bool,
    pub interrupted: bool,
    pub actions: Vec<String>,
    pub approval_mode: String,
    pub mode: String,
    pub agent_profile: String,
    pub harness_architecture: Option<String>,
    pub last_usage_input_tokens: Option<f64>,
    pub last_usage_anchor: Option<UsageAnchor>,
    pub last_error: Option<String>,
}

impl RecoveryResult {
    /// 按键序还原 Node 的对象字面量（契约测试直接比 `JSON.stringify`）。
    pub fn to_js(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("recovered", JsValue::Bool(self.recovered));
        object.set("interrupted", JsValue::Bool(self.interrupted));
        object.set(
            "actions",
            JsValue::Array(
                self.actions
                    .iter()
                    .map(|action| JsValue::from(action.as_str()))
                    .collect(),
            ),
        );
        object.set("approvalMode", JsValue::from(self.approval_mode.as_str()));
        object.set("mode", JsValue::from(self.mode.as_str()));
        object.set("agentProfile", JsValue::from(self.agent_profile.as_str()));
        object.set(
            "harnessArchitecture",
            match &self.harness_architecture {
                Some(value) => JsValue::from(value.as_str()),
                None => JsValue::Null,
            },
        );
        object.set(
            "lastUsageInputTokens",
            match self.last_usage_input_tokens {
                Some(value) => JsValue::Number(value),
                None => JsValue::Null,
            },
        );
        object.set(
            "lastUsageAnchor",
            match &self.last_usage_anchor {
                Some(anchor) => {
                    let mut entry = JsObject::new();
                    entry.set("inputTokens", JsValue::Number(anchor.input_tokens));
                    entry.set("messageCount", JsValue::Number(anchor.message_count as f64));
                    JsValue::Object(entry)
                }
                None => JsValue::Null,
            },
        );
        object.set(
            "lastError",
            match &self.last_error {
                Some(value) => JsValue::from(value.as_str()),
                None => JsValue::Null,
            },
        );
        JsValue::Object(object)
    }

    /// `JSON.stringify(result)`；契约测试的比对口径。
    pub fn to_json_string(&self) -> String {
        self.to_js()
            .stringify()
            .unwrap_or_else(|| "undefined".to_owned())
    }
}

// ---- 条目字段读取（会话文件是良构 JSON，读不到就是 undefined）----

fn field_text(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_string)
        .and_then(JsString::to_utf8)
}

fn entry_type(entry: &JsValue) -> Option<String> {
    field_text(entry, "type")
}

fn entry_message_role(entry: &JsValue) -> Option<String> {
    entry
        .get("message")
        .and_then(|message| field_text(message, "role"))
}

fn entry_message(entry: &JsValue) -> Option<&JsValue> {
    entry.get("message")
}

fn is_message(entry: &JsValue) -> bool {
    entry_type(entry).as_deref() == Some("message")
}

fn is_turn_start(entry: &JsValue) -> bool {
    entry_type(entry).as_deref() == Some("turn_start")
}

fn is_turn_end(entry: &JsValue) -> bool {
    entry_type(entry).as_deref() == Some("turn_end")
}

/// `turn.turnId`：`turn_end` 与 `turn_start` 的配对键。
fn turn_id(entry: &JsValue) -> Option<String> {
    field_text(entry, "turnId")
}

/// `Text#trim()` 的真值：与 JS 的 `\s` 对齐（U+FEFF 也算空白）。
fn has_trimmed_text(text: &str) -> bool {
    !trim_js(text).is_empty()
}

// ---- 回合 / 审批 / 设置投影（Node 的 getter）----

/// `get openTurns`：没有配对 `turn_end` 的 `turn_start`，按时间线顺序。
pub fn open_turns(entries: &[JsValue]) -> Vec<JsValue> {
    let ended: Vec<Option<String>> = entries
        .iter()
        .filter(|entry| is_turn_end(entry))
        .map(turn_id)
        .collect();
    entries
        .iter()
        .filter(|entry| is_turn_start(entry) && !ended.contains(&turn_id(entry)))
        .cloned()
        .collect()
}

/// `get openTurn`：最后一个开着的回合。
pub fn open_turn(entries: &[JsValue]) -> Option<JsValue> {
    open_turns(entries).pop()
}

/// `get lastTurnEnd`：最后一条 `turn_end`。
pub fn last_turn_end(entries: &[JsValue]) -> Option<JsValue> {
    entries
        .iter()
        .rev()
        .find(|entry| is_turn_end(entry))
        .cloned()
}

/// `get openApprovalRequests`：开着的回合里还没有结论的审批请求。
pub fn open_approval_requests(entries: &[JsValue]) -> Vec<JsValue> {
    let open_turn_ids: Vec<Option<String>> = open_turns(entries).iter().map(turn_id).collect();
    if open_turn_ids.is_empty() {
        return Vec::new();
    }
    let answered: Vec<Option<String>> = entries
        .iter()
        .filter(|entry| entry_type(entry).as_deref() == Some("approval"))
        .map(|entry| field_text(entry, "callId"))
        .collect();
    entries
        .iter()
        .filter(|entry| {
            entry_type(entry).as_deref() == Some("approval_requested")
                && open_turn_ids.contains(&turn_id(entry))
                && !answered.contains(&field_text(entry, "callId"))
        })
        .cloned()
        .collect()
}

/// `get sessionSettings`：逐条合并 `session_settings`，键序 = 首次出现的顺序。
pub fn session_settings(entries: &[JsValue]) -> Option<JsValue> {
    const FIELDS: [&str; 7] = [
        "approvalMode",
        "mode",
        "agentProfile",
        "harnessArchitecture",
        "providerId",
        "model",
        "reasoningEffort",
    ];
    let mut settings = JsObject::new();
    for entry in entries {
        if entry_type(entry).as_deref() != Some("session_settings") {
            continue;
        }
        for field in FIELDS {
            if let Some(value) = entry
                .get(field)
                .filter(|value| !matches!(value, JsValue::Undefined))
            {
                settings.set(field, value.clone());
            }
        }
    }
    if settings.is_empty() {
        None
    } else {
        Some(JsValue::Object(settings))
    }
}

// ---- 用量投影 ----

/// `findLastSummaryIndex`：最后一个 `compaction_summary` / `native_compaction`。
fn find_last_summary_index(entries: &[JsValue]) -> Option<usize> {
    entries.iter().rposition(|entry| {
        matches!(
            entry_type(entry).as_deref(),
            Some("compaction_summary") | Some("native_compaction")
        )
    })
}

/// `get lastChatUsage` 的下标：最后一个压缩点之后、`source` 缺省或为 `"chat"` 的 `usage`。
fn last_chat_usage_index(entries: &[JsValue]) -> Option<usize> {
    let boundary = find_last_summary_index(entries).map(|index| index as i64);
    for index in (0..entries.len()).rev() {
        if boundary.is_some_and(|boundary| index as i64 <= boundary) {
            break;
        }
        let entry = &entries[index];
        if entry_type(entry).as_deref() != Some("usage") {
            continue;
        }
        // `entry.source === undefined || entry.source === "chat"`
        let is_chat = match entry.get("source") {
            None | Some(JsValue::Undefined) => true,
            Some(value) => field_text_of(value).as_deref() == Some("chat"),
        };
        if is_chat {
            return Some(index);
        }
    }
    None
}

fn field_text_of(value: &JsValue) -> Option<String> {
    value.as_string().and_then(JsString::to_utf8)
}

/// `get lastChatUsage`。
pub fn last_chat_usage(entries: &[JsValue]) -> Option<JsValue> {
    last_chat_usage_index(entries).map(|index| entries[index].clone())
}

/// `get lastChatUsageAnchor`：inputTokens + 它覆盖到的有效消息数。
///
/// 压缩过的会话不做跨进程推算（摘要前缀让下标对不上），返回 `None`。
pub fn last_chat_usage_anchor(entries: &[JsValue]) -> Option<UsageAnchor> {
    let usage_index = last_chat_usage_index(entries)?;
    let usage = &entries[usage_index];
    let input_tokens = usage.get("inputTokens").and_then(|value| match value {
        JsValue::Number(number) => Some(*number),
        _ => None,
    })?;
    if input_tokens <= 0.0 {
        return None;
    }
    if find_last_summary_index(entries).is_some() {
        return None;
    }
    let trailing = entries[usage_index + 1..]
        .iter()
        .filter(|entry| is_message(entry))
        .count();
    Some(UsageAnchor {
        input_tokens,
        message_count: effective_message_count(entries).saturating_sub(trailing),
    })
}

/// `effectiveMessages.length`（`buildEffectiveMessages` 后过 `repairToolPairs`）。
///
/// 只关心**条数**：`stripThinkingBefore` 与 `applyToolDigests` 都只换内容、不改条数，所以这里
/// 不重建它们的载荷。压缩摘要 / 原生压缩点 / 保留段 / `context_note` 的条数口径与 Node 一致。
pub fn effective_message_count(entries: &[JsValue]) -> usize {
    let summary_index = find_last_summary_index(entries);
    let mut messages: Vec<serde_json::Value> = Vec::new();
    if let Some(index) = summary_index {
        let summary = &entries[index];
        match entry_type(summary).as_deref() {
            Some("compaction_summary") => {
                let text = field_text(summary, "summary").unwrap_or_default();
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": format!("Earlier conversation summary:\n{text}"),
                }));
                let keep = summary
                    .get("keepRecentMessages")
                    .map(js_number)
                    .unwrap_or(0.0);
                if keep > 0.0 {
                    let before: Vec<serde_json::Value> = entries[..index]
                        .iter()
                        .filter(|entry| is_message(entry))
                        .filter_map(|entry| entry_message(entry))
                        .map(js_to_value)
                        .collect();
                    let keep = keep.trunc() as i64;
                    let start = if keep <= 0 {
                        0
                    } else {
                        before.len().saturating_sub(keep as usize)
                    };
                    messages.extend(before[start..].iter().cloned());
                }
            }
            Some("native_compaction") => {
                let text = field_text(summary, "summary").unwrap_or_default();
                messages.push(serde_json::json!({
                    "role": "native_compaction",
                    "content": if text.is_empty() {
                        "Earlier conversation history was compacted server-side by the provider."
                            .to_owned()
                    } else {
                        text
                    },
                }));
            }
            _ => {}
        }
    }
    let start = summary_index.map(|index| index + 1).unwrap_or(0);
    for entry in &entries[start..] {
        match entry_type(entry).as_deref() {
            Some("message") => {
                if let Some(message) = entry_message(entry) {
                    messages.push(js_to_value(message));
                }
            }
            Some("context_note") => {
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": field_text(entry, "content").unwrap_or_default(),
                }));
            }
            _ => {}
        }
    }
    meow_context::repair_tool_pairs(&messages).len()
}

fn js_number(value: &JsValue) -> f64 {
    match value {
        JsValue::Number(number) => *number,
        JsValue::String(text) => text
            .to_utf8()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(f64::NAN),
        JsValue::Bool(true) => 1.0,
        JsValue::Bool(false) => 0.0,
        JsValue::Null => 0.0,
        _ => f64::NAN,
    }
}

fn js_to_value(value: &JsValue) -> serde_json::Value {
    value
        .stringify()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(serde_json::Value::Null)
}

// ---- 恢复 ----

/// `recoverSession`：关闭所有未收尾的回合，返回恢复后的内存状态。
///
/// `ids` 只用于悬挂 user 分支的 `recovered-<uuid8>`；条目 id 由 `store` 的 `StoreEnv` 提供。
pub fn recover_session(
    store: &mut SessionStore,
    ids: &mut dyn IdSource,
) -> Result<RecoveryResult, SessionError> {
    let mut actions: Vec<String> = Vec::new();
    let open = open_turns(store.entries());
    let mut interrupted = false;

    for turn in &open {
        let current_turn = turn_id(turn);
        let entries = store.entries().to_vec();
        let start_index = entries
            .iter()
            .position(|entry| is_turn_start(entry) && turn_id(entry) == current_turn);
        let turn_entries = match start_index {
            Some(index) => entries_between(&entries, index),
            None => Vec::new(),
        };
        let has_user_message = turn_entries
            .iter()
            .any(|entry| is_message(entry) && entry_message_role(entry).as_deref() == Some("user"));
        // 只有「turn_start 之后一条消息都没有」时才补 user：assistant / tool 已经写了的话，
        // append-only 无法把 user 插回它前面。
        let no_messages_in_turn = !turn_entries.iter().any(is_message);
        if !has_user_message && no_messages_in_turn {
            let queued_text = field_text(turn, "queueId").and_then(|queue_id| {
                entries
                    .iter()
                    .find(|entry| {
                        entry_type(entry).as_deref() == Some("queued_prompt")
                            && field_text(entry, "queueId").as_deref() == Some(queue_id.as_str())
                    })
                    .and_then(|entry| field_text(entry, "text"))
            });
            let text = field_text(turn, "text").or(queued_text);
            if let Some(text) = text.filter(|text| has_trimmed_text(text)) {
                let mut message = JsObject::new();
                message.set("role", JsValue::from("user"));
                message.set("content", JsValue::from(text.as_str()));
                store.append_message(&JsValue::Object(message))?;
                actions.push("restored user message".to_owned());
            }
        }

        // 未决审批：先按拒绝结算，避免恢复后出现幽灵弹窗
        let open_approvals: Vec<JsValue> = open_approval_requests(store.entries())
            .into_iter()
            .filter(|entry| turn_id(entry) == current_turn)
            .collect();
        for approval in &open_approvals {
            let call_id = field_text(approval, "callId").unwrap_or_else(|| "undefined".to_owned());
            let tool = field_text(approval, "tool").unwrap_or_else(|| "undefined".to_owned());
            let input = approval.get("input").cloned().unwrap_or(JsValue::Undefined);
            let mut options = JsObject::new();
            if let Some(turn_key) = current_turn.as_deref() {
                options.set("turnId", JsValue::from(turn_key));
            }
            options.set("reason", JsValue::from("restored_denied"));
            store.append_approval(
                call_id,
                tool.clone(),
                &input,
                false,
                &JsValue::Object(options),
            )?;
            actions.push(format!("denied pending approval for {tool}"));
        }

        // assistant 声明了 tool_calls 但没有对应 tool 结果：补配对消息，历史才合法
        let mut tool_results: Vec<Option<String>> = turn_entries
            .iter()
            .filter(|entry| {
                is_message(entry) && entry_message_role(entry).as_deref() == Some("tool")
            })
            .map(|entry| {
                entry_message(entry).and_then(|message| field_text(message, "tool_call_id"))
            })
            .collect();
        let assistant_messages: Vec<&JsValue> = turn_entries
            .iter()
            .filter(|entry| {
                is_message(entry) && entry_message_role(entry).as_deref() == Some("assistant")
            })
            .collect();
        let mut repaired_tools = 0_usize;
        for entry in &assistant_messages {
            let Some(message) = entry_message(entry) else {
                continue;
            };
            let Some(calls) = message.get("tool_calls").and_then(JsValue::as_array) else {
                continue;
            };
            for call in calls {
                let call_id = field_text(call, "id");
                if tool_results.contains(&call_id) {
                    continue;
                }
                let name = call
                    .get("function")
                    .and_then(|function| field_text(function, "name"))
                    .unwrap_or_else(|| "undefined".to_owned());
                let mut result = JsObject::new();
                result.set("role", JsValue::from("tool"));
                result.set(
                    "content",
                    JsValue::from(
                        "Tool call not executed: the app was restarted before it completed.",
                    ),
                );
                result.set(
                    "tool_call_id",
                    match &call_id {
                        Some(id) => JsValue::from(id.as_str()),
                        None => JsValue::Undefined,
                    },
                );
                result.set("name", JsValue::from(name));
                store.append_message(&JsValue::Object(result))?;
                tool_results.push(call_id);
                repaired_tools += 1;
            }
        }
        if repaired_tools > 0 {
            actions.push(format!("repaired {repaired_tools} tool call(s)"));
        }

        // 半截回答：只有与这个回合匹配且尚未落成 assistant 消息时才补
        if let Some(partial) = store.read_partial() {
            let partial_turn = field_text(&partial, "turnId");
            if partial_turn.is_some()
                && partial_turn == current_turn
                && partial_text_is_non_empty(&partial)
            {
                let already_persisted = assistant_messages.iter().any(|entry| {
                    entry_message(entry)
                        .is_some_and(|message| message_content_matches(message, &partial))
                });
                if !already_persisted {
                    let mut message = JsObject::new();
                    message.set("role", JsValue::from("assistant"));
                    message.set(
                        "content",
                        JsValue::from(field_text(&partial, "content").unwrap_or_default().as_str()),
                    );
                    if let Some(reasoning) =
                        field_text(&partial, "reasoning").filter(|text| !text.is_empty())
                    {
                        message.set("reasoning", JsValue::from(reasoning.as_str()));
                    }
                    store.append_message(&JsValue::Object(message))?;
                    actions.push("recovered partial assistant response".to_owned());
                }
                let _ = store.clear_partial();
            }
        }

        let mut turn_end = JsObject::new();
        match current_turn.as_deref() {
            Some(turn_key) => turn_end.set("turnId", JsValue::from(turn_key)),
            None => turn_end.set("turnId", JsValue::Undefined),
        }
        turn_end.set("status", JsValue::from("interrupted"));
        turn_end.set(
            "error",
            JsValue::from("The app was restarted before this turn completed."),
        );
        store.append_turn_end(&JsValue::Object(turn_end))?;
        interrupted = true;
        actions.push("closed interrupted turn".to_owned());
    }

    // 旧写入顺序可能在 user 消息之后、turn_start 之前崩溃；没有 turn 标记也要收尾
    if open.is_empty() {
        let entries = store.entries();
        if let Some(last) = entries.last() {
            if is_message(last) && entry_message_role(last).as_deref() == Some("user") {
                let uuid = ids.next_uuid();
                let recovered = format!("recovered-{}", slice_utf16(&uuid, 8));
                let mut turn_end = JsObject::new();
                turn_end.set("turnId", JsValue::from(recovered.as_str()));
                turn_end.set("status", JsValue::from("interrupted"));
                turn_end.set(
                    "error",
                    JsValue::from("The app was restarted before this turn started."),
                );
                store.append_turn_end(&JsValue::Object(turn_end))?;
                interrupted = true;
                actions.push("closed dangling user message".to_owned());
            }
        }
    }

    // 未闭合的压缩：有摘要则视为完成，否则标记中断
    let entries = store.entries().to_vec();
    let ended_compactions: Vec<Option<String>> = entries
        .iter()
        .filter(|entry| entry_type(entry).as_deref() == Some("compaction_end"))
        .map(|entry| field_text(entry, "compactionId"))
        .collect();
    let open_compactions: Vec<(usize, JsValue)> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry_type(entry).as_deref() == Some("compaction_started")
                && !ended_compactions.contains(&field_text(entry, "compactionId"))
        })
        .map(|(index, entry)| (index, entry.clone()))
        .collect();
    for (start_index, started) in &open_compactions {
        let later_entries = &entries[start_index + 1..];
        let next_start = later_entries
            .iter()
            .position(|entry| entry_type(entry).as_deref() == Some("compaction_started"));
        let scope = match next_start {
            Some(next_start) => &later_entries[..next_start],
            None => later_entries,
        };
        let summary = scope
            .iter()
            .find(|entry| entry_type(entry).as_deref() == Some("compaction_summary"));
        let compaction_id = field_text(started, "compactionId");
        let mut end = JsObject::new();
        match compaction_id.as_deref() {
            Some(id) => end.set("compactionId", JsValue::from(id)),
            None => end.set("compactionId", JsValue::Undefined),
        }
        end.set(
            "status",
            JsValue::from(if summary.is_some() {
                "completed"
            } else {
                "interrupted"
            }),
        );
        if summary.is_none() {
            end.set(
                "error",
                JsValue::from("Compaction was interrupted by the app restart."),
            );
        }
        store.append_compaction_end(&JsValue::Object(end))?;
        actions.push(if summary.is_some() {
            "closed compaction with summary".to_owned()
        } else {
            "marked interrupted compaction".to_owned()
        });
    }

    if !actions.is_empty() {
        store.append_recovery(&JsValue::Array(
            actions
                .iter()
                .map(|action| JsValue::from(action.as_str()))
                .collect(),
        ))?;
        store.flush()?;
    }

    let entries = store.entries().to_vec();
    let settings = session_settings(&entries);
    let last_end = last_turn_end(&entries);
    let approval_mode = settings
        .as_ref()
        .and_then(|settings| field_text(settings, "approvalMode"))
        .map(|mode| normalize_approval_mode(&mode))
        .unwrap_or_else(|| "auto".to_owned());
    let mode = settings
        .as_ref()
        .and_then(|settings| field_text(settings, "mode"))
        .map(|mode| match mode.as_str() {
            "plan" | "goal" => mode,
            _ => "default".to_owned(),
        })
        .unwrap_or_else(|| "default".to_owned());
    let agent_profile = settings
        .as_ref()
        .and_then(|settings| field_text(settings, "agentProfile"))
        .filter(|profile| matches!(profile.as_str(), "standard" | "minimal" | "complex"))
        .unwrap_or_else(|| "standard".to_owned());
    let harness_architecture = settings
        .as_ref()
        .and_then(|settings| field_text(settings, "harnessArchitecture"))
        .filter(|value| !value.is_empty());
    let last_usage_input_tokens = last_chat_usage(&entries)
        .and_then(|usage| usage.get("inputTokens").cloned())
        .and_then(|value| match value {
            JsValue::Number(number) => Some(number),
            _ => None,
        });
    let last_usage_anchor = last_chat_usage_anchor(&entries);
    let last_error = last_end.and_then(|entry| {
        if field_text(&entry, "status").as_deref() == Some("error") {
            field_text(&entry, "error")
        } else {
            None
        }
    });

    Ok(RecoveryResult {
        recovered: !actions.is_empty(),
        interrupted,
        actions,
        approval_mode,
        mode,
        agent_profile,
        harness_architecture,
        last_usage_input_tokens,
        last_usage_anchor,
        last_error,
    })
}

/// `entriesBetween(entries, startIndex)`：遇到 `turn_start` / `turn_end` 就停。
fn entries_between(entries: &[JsValue], start_index: usize) -> Vec<JsValue> {
    let mut result = Vec::new();
    for entry in &entries[start_index + 1..] {
        if is_turn_start(entry) || is_turn_end(entry) {
            break;
        }
        result.push(entry.clone());
    }
    result
}

fn normalize_approval_mode(mode: &str) -> String {
    match mode {
        "default" => "ask".to_owned(),
        "read-only" | "ask" | "auto" | "full" => mode.to_owned(),
        _ => "auto".to_owned(),
    }
}

/// `partial.content.trim() || partial.reasoning?.trim()`（非字符串按空处理）。
fn partial_text_is_non_empty(partial: &JsValue) -> bool {
    let content = field_text(partial, "content").unwrap_or_default();
    if has_trimmed_text(&content) {
        return true;
    }
    field_text(partial, "reasoning").is_some_and(|reasoning| has_trimmed_text(&reasoning))
}

/// `(message.content ?? "") === partial.content && (message.reasoning ?? "") === (partial.reasoning ?? "")`
fn message_content_matches(message: &JsValue, partial: &JsValue) -> bool {
    let message_content = field_text(message, "content").unwrap_or_default();
    let partial_content = field_text(partial, "content").unwrap_or_default();
    if message_content != partial_content {
        return false;
    }
    let message_reasoning = field_text(message, "reasoning").unwrap_or_default();
    let partial_reasoning = field_text(partial, "reasoning").unwrap_or_default();
    message_reasoning == partial_reasoning
}

/// `String#slice(0, end)` 按 UTF-16 码元（uuid 是 ASCII，但口径与 JS 一致）。
fn slice_utf16(text: &str, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    JsString::new(units).slice_to(end).to_string_lossy()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(entries: &str) -> Vec<JsValue> {
        entries
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| JsValue::parse(line).expect("非法 JSON"))
            .collect()
    }

    #[test]
    fn approval_mode_alias_default_means_ask() {
        assert_eq!(normalize_approval_mode("default"), "ask");
        assert_eq!(normalize_approval_mode("read-only"), "read-only");
        assert_eq!(normalize_approval_mode("nonsense"), "auto");
    }

    #[test]
    fn anchor_skips_compacted_sessions_and_ignores_keepalive_usage() {
        let entries = parse(
            r#"{"type":"user","role":"x"}
{"type":"message","message":{"role":"user","content":"hi"}}
{"type":"message","message":{"role":"assistant","content":"hello"}}
{"type":"usage","inputTokens":100,"source":"chat"}
{"type":"usage","inputTokens":999,"source":"keepalive"}
{"type":"turn_end","turnId":"t1","status":"completed"}"#,
        );
        let anchor = last_chat_usage_anchor(&entries).expect("应该有锚点");
        assert_eq!(anchor.input_tokens, 100.0);
        assert_eq!(anchor.message_count, 2);
    }

    #[test]
    fn partial_match_compares_content_and_reasoning() {
        let partial =
            JsValue::parse(r#"{"turnId":"t","content":"half","reasoning":"think"}"#).unwrap();
        let same =
            JsValue::parse(r#"{"role":"assistant","content":"half","reasoning":"think"}"#).unwrap();
        let different = JsValue::parse(r#"{"role":"assistant","content":"half"}"#).unwrap();
        assert!(message_content_matches(&same, &partial));
        assert!(!message_content_matches(&different, &partial));
    }
}
