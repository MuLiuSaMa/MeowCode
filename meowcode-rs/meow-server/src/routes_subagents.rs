//! 子 Agent 路由（`/session/subagents/*`）。
//!
//! # 路由表（↔ `src/server/server.ts`）
//!
//! | 方法 | 路径 | Node 行号 | 磁盘可复刻 | 本模块 |
//! | --- | --- | --- | --- | --- |
//! | GET | `/session/subagents/:agentId/messages` | `:2826` | 是 | 完整实现 |
//! | POST | `/session/subagents/:agentId/abort` | `:2894` | 否（活跃 runtime） | 校验 + `409 not_running` |
//! | POST | `/session/subagents/:agentId/prompt` | `:2910` | 否（活跃 runtime） | 校验 + 投递到会话 actor |
//! | POST | `/session/subagents/:agentId/steer` | `:2939` | 否（活跃 runtime） | 校验 + `404 subagent_steer_failed` |
//!
//! 「当前父会话」与其它会话路由同一条来源：`state.json` 的 `lastSessionFile`。Node 读
//! `runtime.current`；Rust 重新解析同一个 `.jsonl`（写入队列还没刷盘时会少看最后几条，
//! 与 `/session/messages` 的已知偏差相同）。
//!
//! # GET messages
//!
//! 响应体键序是契约（逐字节对齐 `fixtures/subagents/cases.json`）：
//! `agentId, parentSessionId, callId, description, agentType, title, status, createdAt,
//! messages, compaction, compactions, usage, lastTurn, openTurn`。
//!
//! - 父会话不存在 → `404 no_session`；`agentId` 或父会话 id 不是 UUID → `400 invalid_request`；
//! - 转录缺失 / 头部不是 `session` / `agentKind !== "subagent"` / `parentSessionId` 或 `id`
//!   对不上 → `404 subagent_not_found`；
//! - `messages` / `compaction` / `compactions` / `usage` 与 `session-store.ts` 的同名 getter
//!   逐行对齐（内联图片 / 文档剥掉、`usage` 只统计 `source === "chat"` 且按 `roundId` 后写覆盖）；
//! - `status`：`live || openTurn ? "interrupted"` 之外按最后一个 `turn_end.status` 映射
//!   （`completed` / `aborted` / `interrupted` / `error → failed`，其余 `interrupted`）。
//!
//! **偏差（live）**：Node 的 `live` 来自内存里的 `runtime.liveSubagentIds`。Rust 的回合线程
//! 虽然也能跑 `task` 子 Agent，但没有可供 HTTP 处理器查询的活跃子 Agent 注册表，所以这里
//! `live` 恒为 `false`：正在跑的子 Agent 会按转录里的 `openTurn` 报 `interrupted`，而 Node
//! 报 `running`。这条路由因此**没有**进 `desktop/rust-sidecar.cjs` 的路由表——旁路接管会让
//! 运行中的子 Agent 页签显示错误状态。子 Agent 结束后两边一致。
//!
//! # abort / prompt / steer
//!
//! `abort` / `steer` 依赖活跃 runtime（`liveSubagents` / 插话队列），Rust 没有对应状态，
//! 只复刻校验与错误分支：
//!
//! - `abort`：Node 命中活跃子 Agent 才回 `200 { success: true }`，否则 `409 not_running`。
//!   Rust 恒为 `409 not_running`（`Subagent is not running.`）。
//! - `steer`：Node 在活跃表里找不到该 id → `404 subagent_steer_failed`（`Subagent not found.`）。
//!   Rust 恒为该 404（校验顺序与 Node 相同）。
//!
//! `prompt` 先按 Node 的顺序判「已停止」（父会话 `subagent` 汇总里的 `stoppedAt`）与
//! 「转录缺失 / 头部不合法」，分别回 `400` / `404 subagent_prompt_failed`（磁盘可判定）。
//! 通过后把续聊投进父会话的 actor（`routes_prompt::submit_subagent_resume`），回
//! `200 { started: true }`；续聊在后台跑，装配与 `/session/prompt` 的回合同源
//! （`routes_prompt::run_subagent_resume_job`）。已知偏差：Rust 没有 `liveSubagents`，
//! 无法同步判「still running」（Node 此时回 `409 not_running`）；续聊与父会话回合走
//! 同一条会话线程，串行执行（Node 是并行后台）。
//!
//! 契约：`scripts/rust-subagents-contract.mjs`（真实 Node 录制）+
//! `meowcode-rs/fixtures/subagents/cases.json` + `tests/subagents.rs`。

use std::path::PathBuf;

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::Response;

use meow_protocol::ErrorBody;
use meow_session::SessionStore;
use meow_session::json::{JsObject, JsString, JsValue};

use crate::{AppState, json_response, json_text};

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn no_session() -> Response {
    error(StatusCode::NOT_FOUND, "no_session", "No active session.")
}

fn transcript_missing() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "subagent_not_found",
        "Subagent transcript not found.",
    )
}

fn respond(value: JsValue) -> Response {
    match value.stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize the subagent transcript",
        ),
    }
}

fn text_of(value: Option<&JsValue>) -> Option<String> {
    value
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

fn entry_kind(entry: &JsValue) -> Option<String> {
    text_of(entry.get("type"))
}

fn number_of(entry: &JsValue, key: &str) -> Option<f64> {
    match entry.get(key) {
        Some(JsValue::Number(value)) => Some(*value),
        _ => None,
    }
}

/// `readJsonBody`：空 body 当 `{}`。
fn parse_body(body: &Bytes) -> Result<serde_json::Value, Response> {
    if body.is_empty() {
        return Ok(serde_json::Value::Object(Default::default()));
    }
    serde_json::from_slice(body).map_err(|_| invalid_request("Invalid JSON body."))
}

/// `SUBAGENT_ID_PATTERN`（`server.ts:580`）：小写或大写的 8-4-4-4-12 十六进制。
fn is_subagent_id(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lengths = [8, 4, 4, 4, 12];
    parts.iter().zip(lengths).all(|(part, expected)| {
        part.len() == expected && part.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

struct CurrentSession {
    id: String,
    path: PathBuf,
    entries: Vec<JsValue>,
}

/// `state.json` 指向的当前会话；加载失败等同于「没有当前会话」。
fn current_session(state: &AppState) -> Option<CurrentSession> {
    let path = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())?;
    let store = SessionStore::load(&path).ok()?;
    let id = store.id().ok()?;
    Some(CurrentSession {
        id,
        path,
        entries: store.entries().to_vec(),
    })
}

/// 当前会话 id（只用于校验错误分支）。
fn current_session_id(state: &AppState) -> Option<String> {
    current_session(state).map(|session| session.id)
}

/// 父会话里该子 Agent 的转录路径（`sessions/subagents/<parentId>/<agentId>.jsonl`）。
fn transcript_path(state: &AppState, parent_id: &str, agent_id: &str) -> PathBuf {
    state
        .inner
        .catalog
        .sessions_dir()
        .join("subagents")
        .join(parent_id)
        .join(format!("{agent_id}.jsonl"))
}

/// `session.messages`：只留 `message` 条目，非空 images / documents 整键剥掉。
fn projected_messages(entries: &[JsValue]) -> JsValue {
    let mut out = Vec::new();
    for entry in entries {
        if entry_kind(entry).as_deref() != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let images = message.get("images").map(JsValue::js_length).unwrap_or(0);
        let documents = message
            .get("documents")
            .map(JsValue::js_length)
            .unwrap_or(0);
        if images == 0 && documents == 0 {
            out.push(message.clone());
            continue;
        }
        let mut stripped = message.as_object().cloned().unwrap_or_default();
        stripped.set("images", JsValue::Undefined);
        stripped.set("documents", JsValue::Undefined);
        out.push(JsValue::Object(stripped));
    }
    JsValue::Array(out)
}

struct CompactionPoint {
    /// 由 `compaction_started` 开出的点：输出键序 `messageIndex, status, summary?`；
    /// 由单独的 summary 条目开出的点：`messageIndex, summary?, status`。
    from_start: bool,
    id: Option<JsValue>,
    message_index: JsValue,
    summary: Option<JsValue>,
    status: JsValue,
}

/// `compactionPoints` getter（`session-store.ts:1305`）。
fn compaction_points(entries: &[JsValue]) -> Vec<CompactionPoint> {
    let mut points: Vec<CompactionPoint> = Vec::new();
    let mut started: Vec<(JsValue, usize)> = Vec::new();
    let mut message_count = 0.0_f64;

    for entry in entries {
        match entry_kind(entry).as_deref() {
            Some("message") => message_count += 1.0,
            Some("compaction_started") => {
                let id = entry
                    .get("compactionId")
                    .cloned()
                    .unwrap_or(JsValue::Undefined);
                let message_index = entry
                    .get("messageIndex")
                    .filter(|value| !matches!(value, JsValue::Undefined | JsValue::Null))
                    .cloned()
                    .unwrap_or(JsValue::Number(message_count));
                let index = points.len();
                if let Some(slot) = started.iter_mut().find(|(existing, _)| existing == &id) {
                    slot.1 = index;
                } else {
                    started.push((id.clone(), index));
                }
                points.push(CompactionPoint {
                    from_start: true,
                    id: Some(id),
                    message_index,
                    summary: None,
                    status: JsValue::from("interrupted"),
                });
            }
            Some("compaction_summary") | Some("native_compaction") => {
                let summary = entry.get("summary").cloned().unwrap_or(JsValue::Undefined);
                let mut attached = false;
                for point in points.iter_mut().rev() {
                    if point.id.as_ref().is_some_and(JsValue::is_truthy)
                        && !point.summary.as_ref().is_some_and(JsValue::is_truthy)
                    {
                        point.summary = Some(summary.clone());
                        attached = true;
                        break;
                    }
                    if point.summary.as_ref().is_some_and(JsValue::is_truthy) {
                        break;
                    }
                }
                if !attached {
                    points.push(CompactionPoint {
                        from_start: false,
                        id: None,
                        message_index: JsValue::Number(message_count),
                        summary: Some(summary),
                        status: JsValue::from("completed"),
                    });
                }
            }
            Some("compaction_end") => {
                let id = entry
                    .get("compactionId")
                    .cloned()
                    .unwrap_or(JsValue::Undefined);
                if let Some((_, index)) = started.iter().find(|(existing, _)| existing == &id) {
                    points[*index].status =
                        entry.get("status").cloned().unwrap_or(JsValue::Undefined);
                }
            }
            _ => {}
        }
    }
    points
}

fn compaction_points_json(points: &[CompactionPoint]) -> JsValue {
    JsValue::Array(
        points
            .iter()
            .map(|point| {
                let mut object = JsObject::new();
                object.set("messageIndex", point.message_index.clone());
                if !point.from_start {
                    if let Some(summary) = point
                        .summary
                        .as_ref()
                        .filter(|value| !matches!(value, JsValue::Undefined))
                    {
                        object.set("summary", summary.clone());
                    }
                }
                object.set("status", point.status.clone());
                if point.from_start {
                    if let Some(summary) = point
                        .summary
                        .as_ref()
                        .filter(|value| !matches!(value, JsValue::Undefined))
                    {
                        object.set("summary", summary.clone());
                    }
                }
                JsValue::Object(object)
            })
            .collect(),
    )
}

/// `lastCompaction`：最后一个 `summary !== undefined` 的压缩点。
fn last_compaction(points: &[CompactionPoint]) -> JsValue {
    for point in points.iter().rev() {
        let Some(summary) = point
            .summary
            .as_ref()
            .filter(|value| !matches!(value, JsValue::Undefined))
        else {
            continue;
        };
        let mut object = JsObject::new();
        object.set("messageIndex", point.message_index.clone());
        object.set("summary", summary.clone());
        return JsValue::Object(object);
    }
    JsValue::Null
}

/// `session.title`：最后一条 `title` 条目，没有则 `null`。
fn session_title(entries: &[JsValue]) -> JsValue {
    for entry in entries.iter().rev() {
        if entry_kind(entry).as_deref() != Some("title") {
            continue;
        }
        return entry.get("title").cloned().unwrap_or(JsValue::Null);
    }
    JsValue::Null
}

/// `session.openTurn`：最后一个没有配对 `turn_end` 的 `turn_start`。
fn open_turn(entries: &[JsValue]) -> Option<&JsValue> {
    // Node 的 Set 里没有 `turnId` 的 `turn_end` 记成 `undefined`，这里用 `None` 表示。
    let ended: Vec<Option<&JsValue>> = entries
        .iter()
        .filter(|entry| entry_kind(entry).as_deref() == Some("turn_end"))
        .map(|entry| entry.get("turnId"))
        .collect();
    entries.iter().rev().find(|entry| {
        entry_kind(entry).as_deref() == Some("turn_start") && !ended.contains(&entry.get("turnId"))
    })
}

/// `session.lastTurnEnd`：最后一条 `turn_end`。
fn last_turn_end(entries: &[JsValue]) -> Option<&JsValue> {
    entries
        .iter()
        .rev()
        .find(|entry| entry_kind(entry).as_deref() == Some("turn_end"))
}

/// `lastTurn` 响应字段。
fn last_turn(entries: &[JsValue]) -> JsValue {
    let Some(entry) = last_turn_end(entries) else {
        return JsValue::Null;
    };
    let mut turn = JsObject::new();
    turn.set(
        "status",
        entry.get("status").cloned().unwrap_or(JsValue::Undefined),
    );
    if let Some(message) = entry.get("error").filter(|value| value.is_truthy()) {
        turn.set("error", message.clone());
    }
    JsValue::Object(turn)
}

/// `subagentStatusFromTurn`（`server.ts:585`）。
fn status_from_turn(status: Option<&JsValue>) -> &'static str {
    match status
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
    {
        Some(status) if status == "completed" => "completed",
        Some(status) if status == "aborted" => "aborted",
        Some(status) if status == "interrupted" => "interrupted",
        Some(status) if status == "error" => "failed",
        _ => "interrupted",
    }
}

/// `usageTotals` getter（`session-store.ts:1390`）。
///
/// 同一 `roundId` 后写覆盖先写但保留首次插入位置；没有 `roundId` 的旧记录按顺序各算一条。
fn usage_totals(entries: &[JsValue]) -> JsValue {
    let mut merged: Vec<(String, &JsValue)> = Vec::new();
    let mut legacy = 0usize;
    for entry in entries {
        if entry_kind(entry).as_deref() != Some("usage") {
            continue;
        }
        if text_of(entry.get("source")).unwrap_or_else(|| "chat".to_owned()) != "chat" {
            continue;
        }
        let key = match text_of(entry.get("roundId")) {
            Some(round_id) => round_id,
            None => {
                let key = format!("legacy:{legacy}");
                legacy += 1;
                key
            }
        };
        if let Some(slot) = merged.iter_mut().find(|(existing, _)| *existing == key) {
            slot.1 = entry;
        } else {
            merged.push((key, entry));
        }
    }

    let mut input_tokens = 0.0;
    let mut uncached_input_tokens = 0.0;
    let mut output_tokens = 0.0;
    let mut cache_read_tokens = 0.0;
    let mut cache_write_tokens = 0.0;
    let mut cache_input_tokens = 0.0;
    let mut cache_reported = false;
    let has_usage = !merged.is_empty();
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

    let mut object = JsObject::new();
    object.set("inputTokens", JsValue::number(input_tokens));
    object.set(
        "uncachedInputTokens",
        JsValue::number(uncached_input_tokens),
    );
    object.set("outputTokens", JsValue::number(output_tokens));
    object.set("cacheReadTokens", JsValue::number(cache_read_tokens));
    object.set("cacheWriteTokens", JsValue::number(cache_write_tokens));
    object.set("cacheInputTokens", JsValue::number(cache_input_tokens));
    object.set("cacheReported", JsValue::Bool(cache_reported));
    object.set("hasUsage", JsValue::Bool(has_usage));
    JsValue::Object(object)
}

// ---------------------------------------------------------------------------
// GET /session/subagents/:agentId/messages
// ---------------------------------------------------------------------------

/// `GET /session/subagents/:agentId/messages`（`server.ts:2826`）。
pub async fn subagent_messages(
    State(state): State<AppState>,
    UrlPath(agent_id): UrlPath<String>,
) -> Response {
    let Some(parent) = current_session(&state) else {
        return no_session();
    };
    if !is_subagent_id(&agent_id) || !is_subagent_id(&parent.id) {
        return invalid_request("agentId must be a subagent session id.");
    }
    let file_path = transcript_path(&state, &parent.id, &agent_id);
    let store = match SessionStore::load(&file_path) {
        Ok(store) => store,
        Err(_) => return transcript_missing(),
    };
    let entries = store.entries();
    let header = entries.first();
    let matches_header = header.is_some_and(|header| {
        entry_kind(header).as_deref() == Some("session")
            && text_of(header.get("agentKind")).as_deref() == Some("subagent")
            && text_of(header.get("parentSessionId")).as_deref() == Some(parent.id.as_str())
            && text_of(header.get("id")).as_deref() == Some(agent_id.as_str())
    });
    if !matches_header {
        return transcript_missing();
    }
    let header = header.expect("header checked above");

    // Node: live ? "running" : openTurn ? "interrupted" : from(lastTurnEnd)。
    // 活跃表 = 回合宿主登记的插话/中止通道；没有登记时退回转录里的 openTurn。
    let live = crate::turn_host::child_is_running(&agent_id);
    let open = open_turn(entries);
    let status = if live {
        "running".to_owned()
    } else if open.is_some() {
        "interrupted".to_owned()
    } else {
        status_from_turn(last_turn_end(entries).and_then(|entry| entry.get("status"))).to_owned()
    };

    let title = session_title(entries);
    let description = header
        .get("description")
        .filter(|value| !matches!(value, JsValue::Undefined | JsValue::Null))
        .cloned()
        .unwrap_or_else(|| {
            if matches!(title, JsValue::Null | JsValue::Undefined) {
                JsValue::from("子 Agent")
            } else {
                title.clone()
            }
        });
    let points = compaction_points(entries);
    let transcript_usage = usage_totals(entries);

    let mut object = JsObject::new();
    object.set("agentId", JsValue::from(agent_id.clone()));
    object.set("parentSessionId", JsValue::from(parent.id.clone()));
    object.set(
        "callId",
        header
            .get("parentCallId")
            .filter(|value| !matches!(value, JsValue::Undefined | JsValue::Null))
            .cloned()
            .unwrap_or_else(|| JsValue::from("")),
    );
    object.set("description", description);
    object.set(
        "agentType",
        header
            .get("agentType")
            .filter(|value| !matches!(value, JsValue::Undefined | JsValue::Null))
            .cloned()
            .unwrap_or_else(|| JsValue::from("general")),
    );
    object.set("title", title);
    object.set("status", JsValue::from(status));
    object.set(
        "createdAt",
        header
            .get("createdAt")
            .cloned()
            .unwrap_or(JsValue::Undefined),
    );
    object.set("messages", projected_messages(entries));
    object.set("compaction", last_compaction(&points));
    object.set("compactions", compaction_points_json(&points));
    object.set(
        "usage",
        if transcript_usage
            .get("hasUsage")
            .is_some_and(JsValue::is_truthy)
        {
            transcript_usage
        } else {
            JsValue::Null
        },
    );
    object.set("lastTurn", last_turn(entries));
    object.set("openTurn", JsValue::Bool(open.is_some()));
    respond(JsValue::Object(object))
}

// ---------------------------------------------------------------------------
// POST /session/subagents/:agentId/abort
// ---------------------------------------------------------------------------

/// `POST /session/subagents/:agentId/abort`（`server.ts:2894`）。
///
/// 前台子 Agent 在父回合线程里跑，但中止信号按 agentId 登记在
/// [`crate::turn_host::cancel_child`]；取消后子回合以 aborted 收尾，父回合会收到
/// 一条「Subagent aborted」工具回执（即 issue #14 要的“中断回报主会话”）。
pub async fn subagent_abort(
    State(state): State<AppState>,
    UrlPath(agent_id): UrlPath<String>,
) -> Response {
    if current_session_id(&state).is_none() || !is_subagent_id(&agent_id) {
        return invalid_request("agentId must be a subagent session id.");
    }
    if crate::turn_host::cancel_child(&agent_id) {
        return json_response(StatusCode::OK, &serde_json::json!({ "success": true }));
    }
    error(
        StatusCode::CONFLICT,
        "not_running",
        "Subagent is not running.",
    )
}

// ---------------------------------------------------------------------------
// POST /session/subagents/:agentId/steer
// ---------------------------------------------------------------------------

/// `POST /session/subagents/:agentId/steer`（`server.ts:2939`）。
///
/// Node 的 `steerSubagent` 只在活跃表里找 id，找不到就是 `Subagent not found.`（404）。
/// Rust 的活跃表是回合宿主登记的插话通道（按 agentId）；找到就投递并广播
/// `subagent_steer_queued`，由子宿主在下一轮工具批次后注入并回 `delivered` / `dropped`。
pub async fn subagent_steer(
    State(state): State<AppState>,
    UrlPath(agent_id): UrlPath<String>,
    body: Bytes,
) -> Response {
    let Some(parent_session) = current_session_id(&state) else {
        return invalid_request("agentId must be a subagent session id.");
    };
    if !is_subagent_id(&agent_id) {
        return invalid_request("agentId must be a subagent session id.");
    }
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let message = value
        .get("message")
        .and_then(|message| message.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if message.is_empty() {
        return invalid_request("message must not be empty.");
    }
    let (steer_id, parent_session) =
        match crate::turn_host::steer_child(&agent_id, &parent_session, message) {
            Ok(result) => result,
            Err(crate::turn_host::SteerChildError::NotFound) => {
                return error(
                    StatusCode::NOT_FOUND,
                    "subagent_steer_failed",
                    "Subagent not found.",
                );
            }
            Err(crate::turn_host::SteerChildError::TooLong) => {
                return error(
                    StatusCode::CONFLICT,
                    "subagent_steer_failed",
                    "Steer message is too long (max 4000 characters).",
                );
            }
            Err(crate::turn_host::SteerChildError::TooMany) => {
                return error(
                    StatusCode::CONFLICT,
                    "subagent_steer_failed",
                    "At most 8 pending steers per turn.",
                );
            }
        };
    let event = meow_events::MeowEvent::with_meta(
        meow_events::EventPayload::SubagentSteerQueued(meow_events::SubagentSteerQueued {
            session_id: agent_id.clone(),
            steer_id,
            text: message.to_owned(),
        }),
        meow_events::AgentEventMeta {
            agent_id: Some(agent_id),
            parent_session_id: Some(parent_session),
            agent_description: None,
        },
    );
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.to_json_string()) {
        state.inner.events.publish(&value);
    }
    json_response(StatusCode::OK, &serde_json::json!({ "mode": "queued" }))
}

// ---------------------------------------------------------------------------
// POST /session/subagents/:agentId/prompt
// ---------------------------------------------------------------------------

/// `session.subagents` 汇总里该 Agent 最后一次出现的 `stoppedAt`。
fn subagent_stopped_at(entries: &[JsValue], agent_id: &str) -> bool {
    let mut stopped = false;
    for entry in entries {
        if entry_kind(entry).as_deref() != Some("subagent") {
            continue;
        }
        if text_of(entry.get("agentId")).as_deref() != Some(agent_id) {
            continue;
        }
        stopped = entry
            .get("stoppedAt")
            .is_some_and(|value| value.is_truthy());
    }
    stopped
}

/// `loadOwnedSubagentStore`（`runtime.ts:6935`）的磁盘判定部分。
fn owned_transcript(state: &AppState, parent_id: &str, agent_id: &str) -> Option<PathBuf> {
    let path = transcript_path(state, parent_id, agent_id);
    let store = SessionStore::load(&path).ok()?;
    let header = store.entries().first()?;
    let valid = entry_kind(header).as_deref() == Some("session")
        && text_of(header.get("agentKind")).as_deref() == Some("subagent")
        && text_of(header.get("parentSessionId")).as_deref() == Some(parent_id);
    valid.then_some(path)
}

/// `POST /session/subagents/:agentId/prompt`（`server.ts:2910`）。
///
/// 磁盘可判定的失败分支与 Node 一致（已停止 / 转录缺失）；通过后把续聊投进父会话的
/// actor，回 `200 { started: true }`（投递失败回 500，不假装成功）。
pub async fn subagent_prompt(
    State(state): State<AppState>,
    UrlPath(agent_id): UrlPath<String>,
    body: Bytes,
) -> Response {
    let Some(parent) = current_session(&state) else {
        return invalid_request("agentId must be a subagent session id.");
    };
    if !is_subagent_id(&agent_id) {
        return invalid_request("agentId must be a subagent session id.");
    }
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let message = value
        .get("message")
        .and_then(|message| message.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if message.is_empty() {
        return invalid_request("message must not be empty.");
    }
    if crate::turn_host::child_is_running(&agent_id) {
        return error(
            StatusCode::CONFLICT,
            "subagent_prompt_failed",
            "Subagent is still running.",
        );
    }
    if subagent_stopped_at(&parent.entries, &agent_id) {
        return error(
            StatusCode::BAD_REQUEST,
            "subagent_prompt_failed",
            "Subagent was stopped and cannot be resumed; spawn a new subagent instead.",
        );
    }
    if owned_transcript(&state, &parent.id, &agent_id).is_none() {
        return error(
            StatusCode::NOT_FOUND,
            "subagent_prompt_failed",
            "Subagent not found.",
        );
    }
    if !crate::routes_prompt::submit_subagent_resume(
        state.inner.events.clone(),
        state.approvals(),
        &parent.path,
        &agent_id,
        message,
    ) {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "subagent_prompt_failed",
            "Failed to start the subagent turn.",
        );
    }
    json_response(StatusCode::OK, &serde_json::json!({ "started": true }))
}
