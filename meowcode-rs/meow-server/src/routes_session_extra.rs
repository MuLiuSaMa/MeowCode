//! 会话补漏的 5 条路由。本文件是路由表与共用工具 + `GET /session`；
//! 其余三条拆在同级模块里（单文件不超过 600 行）：
//! - `routes_workspace_files.rs`：`GET /workspace/files`
//! - `routes_session_compact.rs`：`POST /session/compact`
//! - `routes_session_restore.rs`：`POST /session/checkpoints/restore`
//!
//! 事实来源：`D:/MeowCode/src/server/server.ts`（行号见每个 handler 的注释）与它调用的
//! `src/agent/session-store.ts` / `src/agent/session-derive.ts` / `src/agent/search.ts` /
//! `src/agent/models-list.ts`。
//!
//! Rust 侧没有常驻 runtime：`/session` 的磁盘可还原字段逐条从 `state.json` 指向的会话文件重建，
//! 纯内存字段（`running` / `pendingApproval` / `queuedPrompts` / `compacting` 等）按「没有活跃回合」
//! 取假值；已知偏差全部写在 `handoff-SID.md`。
//!
//! 顶层错误口径：Node 的 `server.ts:5610-5613` 把所有未捕获异常统一成
//! `400 invalid_request` + `error.message`，所以 `/session/compact` 的可预期失败也是 400。

use std::path::PathBuf;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use meow_protocol::ErrorBody;
use meow_session::SessionStore;
use meow_session::json::{JsObject, JsString, JsValue};
use serde_json::Value;

use crate::{AppState, json_response, json_text};

pub fn router(state: AppState) -> Router<AppState> {
    let _ = &state;
    Router::new()
        .route("/session", get(get_session))
        .route(
            "/workspace/files",
            get(crate::routes_workspace_files::workspace_files),
        )
        .route(
            "/session/compact",
            post(crate::routes_session_compact::compact_session),
        )
        .route(
            "/session/checkpoints/restore",
            post(crate::routes_session_restore::restore_checkpoint),
        )
        .route("/provider/models", post(provider_models))
}

// ---------------------------------------------------------------------------
// 共用小工具
// ---------------------------------------------------------------------------

pub(crate) fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

pub(crate) fn no_session() -> Response {
    error(StatusCode::NOT_FOUND, "no_session", "No active session.")
}

pub(crate) fn respond(value: JsValue) -> Response {
    match value.stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize the response",
        ),
    }
}

pub(crate) fn parse_body(body: &Bytes) -> Result<Value, String> {
    if body.is_empty() {
        // `readJsonBody`：`if (!chunks.length) return {} as T`
        return Ok(Value::Object(serde_json::Map::new()));
    }
    serde_json::from_slice(body).map_err(|error| error.to_string())
}

pub(crate) fn text_of(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

pub(crate) fn type_of(entry: &JsValue) -> Option<String> {
    text_of(entry, "type")
}

pub(crate) fn number_of(value: &JsValue, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

pub(crate) fn current_session(state: &AppState) -> Option<(PathBuf, SessionStore)> {
    let path = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())?;
    let store = SessionStore::load(&path).ok()?;
    Some((path, store))
}

pub(crate) fn header_cwd(store: &SessionStore) -> Option<String> {
    store
        .entries()
        .first()
        .and_then(|header| text_of(header, "cwd"))
}

/// `lastSetting(store, key)`（`session-recovery.ts:214-224`）：最后一条带该键的
/// `session_settings` 条目；空串也算「有值」。
pub(crate) fn last_setting(entries: &[JsValue], key: &str) -> Option<JsValue> {
    for entry in entries.iter().rev() {
        if type_of(entry).as_deref() != Some("session_settings") {
            continue;
        }
        if let Some(value) = entry.get(key) {
            if !matches!(value, JsValue::Undefined) {
                return Some(value.clone());
            }
        }
    }
    None
}

/// `normalizeApprovalMode`（`types.ts:775-781`）。
pub(crate) fn normalize_approval_mode(value: Option<String>) -> String {
    match value.as_deref() {
        Some("default") => "ask".to_owned(),
        Some(value @ ("read-only" | "ask" | "auto" | "full")) => value.to_owned(),
        _ => "auto".to_owned(),
    }
}

/// `normalizeSessionMode`（`types.ts:801-803`）；runtime 的默认值是 `default`（`runtime.ts:2530`）。
fn normalize_session_mode(value: Option<String>) -> String {
    match value.as_deref() {
        Some(value @ ("plan" | "goal")) => value.to_owned(),
        _ => "default".to_owned(),
    }
}

/// `normalizeAgentProfile`（`agent-profiles.ts:179-181`）；默认 `standard`（`runtime.ts:2533`）。
fn normalize_agent_profile(value: Option<String>) -> String {
    match value.as_deref() {
        Some(value @ ("standard" | "minimal" | "complex")) => value.to_owned(),
        _ => "standard".to_owned(),
    }
}

/// `currentHarnessArchitecture = harnessArchitecture ?? agentProfile`（`runtime.ts:2899-2901`）。
fn harness_architecture(entries: &[JsValue], profile: &str) -> String {
    match last_setting(entries, "harnessArchitecture").and_then(|value| {
        value
            .as_string()
            .map(JsString::to_string_lossy)
            .filter(|text| !text.is_empty())
    }) {
        Some(architecture) => architecture,
        None => profile.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// GET /session（server.ts:1350-1396）
// ---------------------------------------------------------------------------

async fn get_session(State(state): State<AppState>) -> Response {
    let Some((session_path, store)) = current_session(&state) else {
        return no_session();
    };
    let entries = store.entries();
    let Some(header) = entries.first() else {
        return no_session();
    };
    let session_id = store.id().unwrap_or_default();
    let approval_mode = normalize_approval_mode(
        last_setting(entries, "approvalMode")
            .and_then(|value| value.as_string().map(JsString::to_string_lossy)),
    );
    let mode = normalize_session_mode(
        last_setting(entries, "mode")
            .and_then(|value| value.as_string().map(JsString::to_string_lossy)),
    );
    let agent_profile = normalize_agent_profile(
        last_setting(entries, "agentProfile")
            .and_then(|value| value.as_string().map(JsString::to_string_lossy)),
    );

    let mut out = JsObject::new();
    out.set("id", JsValue::from(session_id.clone()));
    out.set("cwd", header.get("cwd").cloned().unwrap_or(JsValue::Null));
    // `worktree: session.worktree ?? null`
    out.set(
        "worktree",
        header
            .get("worktree")
            .filter(|value| value.is_truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    out.set(
        "filePath",
        JsValue::from(store.file_path().to_string_lossy().into_owned()),
    );
    out.set(
        "createdAt",
        header.get("createdAt").cloned().unwrap_or(JsValue::Null),
    );
    // `messageCount: session.messages.length`
    let message_count = entries
        .iter()
        .filter(|entry| type_of(entry).as_deref() == Some("message"))
        .count();
    out.set("messageCount", JsValue::number(message_count as f64));
    out.set("title", last_title(entries).unwrap_or(JsValue::Null));
    out.set("plan", current_plan(entries));
    out.set("compactionSummary", compaction_summary(entries));
    // ---- 进程内 runtime 的投影 ----
    let running_session_ids = crate::routes_prompt::running_session_ids();
    let current_queue = crate::routes_prompt::session_queue(&session_path);
    // `running` 是当前 runtime 正在跑回合；`runningSessionIds` 还含只有排队项的会话。
    let running = current_queue.as_ref().is_some_and(|queue| queue.running());
    out.set("running", JsValue::Bool(running));
    out.set(
        "runningSessionId",
        if running {
            JsValue::from(session_id.clone())
        } else {
            JsValue::Null
        },
    );
    out.set(
        "runningSessionIds",
        JsValue::array(
            running_session_ids
                .iter()
                .cloned()
                .map(JsValue::from)
                .collect(),
        ),
    );
    let pending_entries = crate::approvals::shared().pending_entries();
    let current_pending = pending_entries
        .iter()
        .find(|entry| entry.request.session_id == session_id && entry.request.agent_id.is_none())
        .map(|entry| pending_approval_value(&entry.request, entry.requested_at_ms))
        .unwrap_or(JsValue::Null);
    out.set("pendingApproval", current_pending);
    out.set(
        "pendingApprovals",
        JsValue::array(
            pending_entries
                .iter()
                .map(|entry| pending_approval_value(&entry.request, entry.requested_at_ms))
                .collect(),
        ),
    );
    let pending_ask = crate::ask_broker::shared()
        .pending_ask_for_session(&session_id)
        .map(|(call_id, questions)| {
            let mut object = JsObject::new();
            object.set("callId", JsValue::from(call_id.as_str()));
            object.set("sessionId", JsValue::from(session_id.as_str()));
            let questions = serde_json::to_value(&questions)
                .ok()
                .and_then(|value| JsValue::parse(&value.to_string()).ok())
                .unwrap_or_else(|| JsValue::array(Vec::new()));
            object.set("questions", questions);
            JsValue::Object(object)
        })
        .unwrap_or(JsValue::Null);
    out.set("pendingAsk", pending_ask);
    let queued_prompts = current_queue
        .as_ref()
        .map(|queue| queue.snapshots())
        .unwrap_or_default()
        .into_iter()
        .map(|item| {
            let mut object = JsObject::new();
            object.set("id", JsValue::from(item.id));
            object.set("text", JsValue::from(item.text));
            JsValue::Object(object)
        })
        .collect();
    out.set("queuedPrompts", JsValue::array(queued_prompts));
    // `recoveredPrompts` 只展示「进程重启后遗留、当前没有活跃队列持有」的项：
    // 活跃排队项已经以 `queued_prompt` 落盘，但仍在内存队列里（或正由本队列执行），
    // 不能同时显示成「上次退出时还没发送」。
    let live_queue_ids: std::collections::HashSet<String> = current_queue
        .as_ref()
        .map(|queue| {
            let mut ids: std::collections::HashSet<String> =
                queue.snapshots().into_iter().map(|item| item.id).collect();
            if let Some(id) = queue.running_queue_id() {
                ids.insert(id);
            }
            // 已从内存队列移除、但宿主的代写槽还挂着 `queued_prompt_removed` 的项
            // 也不能当作「上次退出遗留」显示。
            ids.extend(queue.pending_removed_ids());
            ids
        })
        .unwrap_or_default();
    let recovered = crate::routes_session_write::recovered_queue(entries)
        .into_iter()
        .filter(|item| {
            item.get("id")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .is_none_or(|id| !live_queue_ids.contains(&id))
        })
        .collect();
    out.set("recoveredPrompts", JsValue::array(recovered));
    out.set("approvalMode", JsValue::from(approval_mode));
    out.set("mode", JsValue::from(mode));
    out.set("agentProfile", JsValue::from(agent_profile.clone()));
    out.set(
        "harnessArchitecture",
        JsValue::from(harness_architecture(entries, &agent_profile)),
    );
    out.set("lastTurn", last_turn(entries));
    out.set(
        "compactingSessionIds",
        JsValue::array(
            crate::routes_session_compact::compacting_session_ids()
                .into_iter()
                .map(JsValue::from)
                .collect(),
        ),
    );
    // `runtime.lastError` 在切会话时来自 `session-recovery.ts:232`（最后一个 turn_end 的错误）
    out.set("lastError", last_error(entries));
    out.set("usage", usage_totals(entries).unwrap_or(JsValue::Null));
    out.set("metrics", last_turn_metrics(entries));
    out.set("subagents", JsValue::array(subagents(entries, &session_id)));
    respond(JsValue::Object(out))
}

/// `PendingApproval` 的线上形状（`/session` 快照里的待审批项）。
fn pending_approval_value(
    request: &meow_core::approval::ApprovalRequest,
    requested_at_ms: u64,
) -> JsValue {
    let mut object = JsObject::new();
    object.set("callId", JsValue::from(request.call_id.as_str()));
    // 子 Agent 审批在前端挂在父会话名下展示（与 SSE `handleSubagentEvent` 的 sessionId 口径一致）。
    let child_parent_id = if request.agent_id.is_some() {
        Some(
            request
                .parent_session_id
                .as_deref()
                .unwrap_or(request.session_id.as_str()),
        )
    } else {
        None
    };
    object.set(
        "sessionId",
        JsValue::from(child_parent_id.unwrap_or(request.session_id.as_str())),
    );
    if let Some(parent_id) = child_parent_id {
        object.set("parentSessionId", JsValue::from(parent_id));
    }
    if let Some(agent_id) = request.agent_id.as_deref() {
        object.set("agentId", JsValue::from(agent_id));
    }
    if request.agent_id.is_some() {
        if let Some(description) = request.agent_description.as_deref() {
            object.set("agentDescription", JsValue::from(description));
        }
    }
    object.set(
        "workspace",
        request
            .workspace
            .as_deref()
            .map(JsValue::from)
            .unwrap_or(JsValue::Null),
    );
    object.set("tool", JsValue::from(request.tool.as_str()));
    object.set(
        "input",
        JsValue::parse(&request.input.to_string()).unwrap_or(JsValue::Null),
    );
    if let Some(diff) = request.diff.as_deref() {
        object.set("diff", JsValue::from(diff));
    }
    if let Some(risk) = request.risk.as_ref()
        && let Ok(value) = serde_json::to_value(risk)
        && let Ok(value) = JsValue::parse(&value.to_string())
    {
        object.set("risk", value);
    }
    if request.stale {
        object.set("stale", JsValue::from(true));
    }
    if let Some(hook_reason) = request.hook_reason.as_deref() {
        object.set("hookReason", JsValue::from(hook_reason));
    }
    if let Some(escape) = request.sandbox_escape.as_ref()
        && let Ok(value) = serde_json::to_value(escape)
        && let Ok(value) = JsValue::parse(&value.to_string())
    {
        object.set("sandboxEscape", value);
    }
    object.set("requestedAt", JsValue::number(requested_at_ms as f64));
    JsValue::Object(object)
}

pub(crate) fn last_title(entries: &[JsValue]) -> Option<JsValue> {
    for entry in entries.iter().rev() {
        if type_of(entry).as_deref() == Some("title") {
            return Some(entry.get("title").cloned().unwrap_or(JsValue::Undefined));
        }
    }
    None
}

/// `session.currentPlan`（`session-store.ts:1269-1281`）。
fn current_plan(entries: &[JsValue]) -> JsValue {
    for entry in entries.iter().rev() {
        if type_of(entry).as_deref() != Some("plan") {
            continue;
        }
        let mut plan = JsObject::new();
        plan.set(
            "steps",
            entry.get("steps").cloned().unwrap_or(JsValue::Undefined),
        );
        if entry.get("explanation").is_some_and(JsValue::is_truthy) {
            plan.set(
                "explanation",
                entry
                    .get("explanation")
                    .cloned()
                    .unwrap_or(JsValue::Undefined),
            );
        }
        return JsValue::Object(plan);
    }
    JsValue::Null
}

/// `session.currentCompactionSummary`（`session-store.ts:1283-1291`）。
fn compaction_summary(entries: &[JsValue]) -> JsValue {
    for entry in entries.iter().rev() {
        if matches!(
            type_of(entry).as_deref(),
            Some("compaction_summary") | Some("native_compaction")
        ) {
            // getter 直接返回 `entry.summary`：缺失是 undefined，JSON 里整键消失
            return entry.get("summary").cloned().unwrap_or(JsValue::Undefined);
        }
    }
    JsValue::Null
}

/// `session.usageTotals`（`session-store.ts:1390-1440`）：只累计 `source === "chat"`，
/// 同一 `roundId` 后写覆盖先写（`Map.set` 保位）。
fn usage_totals(entries: &[JsValue]) -> Option<JsValue> {
    let mut merged: Vec<(String, &JsValue)> = Vec::new();
    let mut legacy = 0usize;
    for entry in entries {
        if type_of(entry).as_deref() != Some("usage") {
            continue;
        }
        let source_ok = match entry.get("source") {
            // `entry.source ?? "chat"`：null / undefined 都按主对话累计
            None | Some(JsValue::Null) | Some(JsValue::Undefined) => true,
            Some(JsValue::String(text)) => text.to_string_lossy() == "chat",
            Some(_) => false,
        };
        if !source_ok {
            continue;
        }
        let key = match entry.get("roundId").and_then(JsValue::as_string) {
            Some(round) => round.to_string_lossy(),
            None => {
                let key = format!("legacy:{legacy}");
                legacy += 1;
                key
            }
        };
        match merged.iter_mut().find(|(existing, _)| *existing == key) {
            Some(slot) => slot.1 = entry,
            None => merged.push((key, entry)),
        }
    }
    if merged.is_empty() {
        return None;
    }
    let mut input_tokens = 0.0;
    let mut uncached_input_tokens = 0.0;
    let mut output_tokens = 0.0;
    let mut cache_read_tokens = 0.0;
    let mut cache_write_tokens = 0.0;
    let mut cache_input_tokens = 0.0;
    let mut cache_reported = false;
    for (_, entry) in &merged {
        if let Some(value) = number_of(entry, "inputTokens") {
            input_tokens += value;
        }
        if let Some(value) = number_of(entry, "uncachedInputTokens") {
            uncached_input_tokens += value;
        }
        if let Some(value) = number_of(entry, "outputTokens") {
            output_tokens += value;
        }
        if let Some(value) = number_of(entry, "cacheReadTokens") {
            cache_reported = true;
            cache_read_tokens += value;
            if let Some(input) = number_of(entry, "inputTokens") {
                cache_input_tokens += input;
            }
        }
        if let Some(value) = number_of(entry, "cacheWriteTokens") {
            cache_write_tokens += value;
        }
    }
    let mut usage = JsObject::new();
    usage.set("inputTokens", JsValue::number(input_tokens));
    usage.set(
        "uncachedInputTokens",
        JsValue::number(uncached_input_tokens),
    );
    usage.set("outputTokens", JsValue::number(output_tokens));
    usage.set("cacheReadTokens", JsValue::number(cache_read_tokens));
    usage.set("cacheWriteTokens", JsValue::number(cache_write_tokens));
    usage.set("cacheInputTokens", JsValue::number(cache_input_tokens));
    usage.set("cacheReported", JsValue::Bool(cache_reported));
    usage.set("hasUsage", JsValue::Bool(true));
    Some(JsValue::Object(usage))
}

/// `recovery.lastError`（`session-recovery.ts:232`）：只看最后一个 `turn_end`，
/// `status === "error"` 时取 `error ?? null`。
fn last_error(entries: &[JsValue]) -> JsValue {
    for entry in entries.iter().rev() {
        if type_of(entry).as_deref() != Some("turn_end") {
            continue;
        }
        if text_of(entry, "status").as_deref() == Some("error") {
            return entry.get("error").cloned().unwrap_or(JsValue::Null);
        }
        return JsValue::Null;
    }
    JsValue::Null
}

/// `session.lastTurnMetrics`（`session-store.ts:1362-1388`）。
/// `session.lastTurn`：最后一条 `turn_end` 的状态（切回会话时恢复「中断」提示等）。
fn last_turn(entries: &[JsValue]) -> JsValue {
    let Some(end) = entries
        .iter()
        .rev()
        .find(|entry| type_of(entry).as_deref() == Some("turn_end"))
    else {
        return JsValue::Null;
    };
    let Some(status) = end.get("status").and_then(JsValue::as_string) else {
        return JsValue::Null;
    };
    let mut object = JsObject::new();
    object.set("status", JsValue::String(status.clone()));
    if let Some(error) = end.get("error").and_then(JsValue::as_string) {
        object.set("error", JsValue::String(error.clone()));
    }
    JsValue::Object(object)
}

fn last_turn_metrics(entries: &[JsValue]) -> JsValue {
    for entry in entries.iter().rev() {
        if type_of(entry).as_deref() != Some("metrics") {
            continue;
        }
        let mut metrics = JsObject::new();
        for key in ["tokensPerSecond", "responseMs", "firstTokenMs"] {
            if let Some(value) = number_of(entry, key) {
                metrics.set(key, JsValue::number(value));
            }
        }
        return JsValue::Object(metrics);
    }
    JsValue::Null
}

/// `session.subagents`（`session-store.ts:1231-1252`）：同一 `agentId` 以最后一条为准，
/// 按首次出现顺序返回。`running` 但不在 live 注册表里 → `interrupted`（Node 在进程重启后也这样）。
fn subagents(entries: &[JsValue], session_id: &str) -> Vec<JsValue> {
    let mut merged: Vec<(String, &JsValue)> = Vec::new();
    for entry in entries {
        if type_of(entry).as_deref() != Some("subagent") {
            continue;
        }
        let Some(agent_id) = text_of(entry, "agentId") else {
            continue;
        };
        match merged
            .iter_mut()
            .find(|(existing, _)| *existing == agent_id)
        {
            Some(slot) => slot.1 = entry,
            None => merged.push((agent_id, entry)),
        }
    }
    merged
        .into_iter()
        .map(|(_, entry)| {
            let mut item = JsObject::new();
            item.set(
                "agentId",
                entry.get("agentId").cloned().unwrap_or(JsValue::Null),
            );
            item.set("parentSessionId", JsValue::from(session_id.to_owned()));
            for key in ["callId", "description"] {
                // Node 直接展开 `entry.callId`：缺失是 undefined，序列化时整键消失
                item.set(key, entry.get(key).cloned().unwrap_or(JsValue::Undefined));
            }
            if let Some(agent_type) = entry.get("agentType").filter(|value| value.is_truthy()) {
                item.set("agentType", agent_type.clone());
            }
            if entry.get("background").is_some_and(JsValue::is_truthy) {
                item.set("background", JsValue::Bool(true));
            }
            let status = match entry.get("status") {
                Some(JsValue::String(text)) => {
                    let text = text.to_string_lossy();
                    // 进程里还在跑的子 Agent 报 running；只有孤儿 openTurn 才归为 interrupted。
                    let live = text_of(entry, "agentId")
                        .is_some_and(|agent_id| crate::turn_host::child_is_running(&agent_id));
                    JsValue::from(if text == "running" && !live {
                        "interrupted".to_owned()
                    } else {
                        text
                    })
                }
                other => other.cloned().unwrap_or(JsValue::Undefined),
            };
            item.set("status", status);
            item.set(
                "startedAt",
                entry
                    .get("startedAt")
                    .cloned()
                    .unwrap_or(JsValue::Undefined),
            );
            if let Some(value) = entry.get("endedAt").filter(|value| value.is_truthy()) {
                item.set("endedAt", value.clone());
            }
            if let Some(value) = number_of(entry, "durationMs") {
                item.set("durationMs", JsValue::number(value));
            }
            if let Some(value) = entry.get("error").filter(|value| value.is_truthy()) {
                item.set("error", value.clone());
            }
            if let Some(value) = entry.get("usage").filter(|value| value.is_truthy()) {
                item.set("usage", value.clone());
            }
            if let Some(value) = entry.get("stoppedAt").filter(|value| value.is_truthy()) {
                item.set("stoppedAt", value.clone());
            }
            JsValue::Object(item)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// POST /provider/models（server.ts:5096-5122）
// ---------------------------------------------------------------------------

async fn provider_models(State(_state): State<AppState>, body: Bytes) -> Response {
    let request = match parse_body(&body) {
        Ok(request) => request,
        Err(message) => return error(StatusCode::BAD_REQUEST, "invalid_request", message),
    };
    // `runtime.providersConfig.find(provider => provider.id === body.providerId)`
    let stored = request
        .get("providerId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .and_then(|id| {
            crate::provider_registry::providers()
                .into_iter()
                .find(|provider| provider.get("id").and_then(Value::as_str) == Some(id))
        });
    let options = match crate::provider_models::resolve(&request, stored.as_ref()) {
        Ok(options) => options,
        Err(message) => return error(StatusCode::BAD_REQUEST, "invalid_request", message),
    };
    match crate::provider_models::list_models(&options).await {
        Ok(models) => {
            let mut out = JsObject::new();
            out.set(
                "models",
                JsValue::array(models.into_iter().map(JsValue::from).collect()),
            );
            respond(JsValue::Object(out))
        }
        Err(message) => error(StatusCode::BAD_GATEWAY, "provider_models_failed", message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_pending_approval_snapshot_uses_parent_session_id() {
        let mut req = meow_core::approval::ApprovalRequest {
            call_id: "c1".to_owned(),
            session_id: "child-1".to_owned(),
            workspace: Some("D:/w".to_owned()),
            parent_session_id: Some("parent-1".to_owned()),
            agent_id: Some("child-1".to_owned()),
            agent_description: Some("Implementer".to_owned()),
            tool: "run_command".to_owned(),
            input: serde_json::json!({"command": "echo"}),
            diff: None,
            risk: None,
            stale: false,
            hook_reason: None,
            sandbox_escape: None,
        };
        let value = pending_approval_value(&req, 12345);
        assert_eq!(text_of(&value, "sessionId").as_deref(), Some("parent-1"));
        assert_eq!(
            text_of(&value, "parentSessionId").as_deref(),
            Some("parent-1")
        );
        assert_eq!(text_of(&value, "agentId").as_deref(), Some("child-1"));
        assert_eq!(
            text_of(&value, "agentDescription").as_deref(),
            Some("Implementer")
        );
        assert_eq!(number_of(&value, "requestedAt"), Some(12345.0));

        req.agent_id = None;
        req.parent_session_id = None;
        req.agent_description = None;
        let main_value = pending_approval_value(&req, 99);
        assert_eq!(
            text_of(&main_value, "sessionId").as_deref(),
            Some("child-1")
        );
        assert!(text_of(&main_value, "agentId").is_none());
        assert_eq!(number_of(&main_value, "requestedAt"), Some(99.0));
    }
}
