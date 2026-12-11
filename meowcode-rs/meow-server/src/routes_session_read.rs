//! 当前会话的只读投影：`GET /session/plan`、`/session/checkpoints`、`/session/changes`
//! （↔ `src/server/server.ts:1397`、`:2346`、`:1517` 与 `src/agent/session-store.ts` 的
//! `currentPlan` / `checkpoints` / `fileChanges` getter）。
//!
//! 三条都只读会话文件；「当前会话」来自 `state.json` 的 `lastSessionFile`（与 `/session/messages`
//! 同一条来源）。Node 从内存里的 `runtime.current` 读，Rust 重新解析同一个 `.jsonl`：
//!  - Node 的写队列还没刷盘时，Rust 会少看到最后几条（读路由的已知偏差）；
//!  - `state.json` 缺失时 Node 会回落到「工作区里最近更新的会话」，Rust 这里没有回落
//!    （`meow-store::history::current_session_file` 只认 state.json），此时三条都回空。
//!
//! 键序与 Node 的对象字面量一致，全部用 `meow_session::json` 拼装：
//!  - plan：`{ steps, explanation? }`；
//!  - checkpoint：`id, timestamp, label?, auto, turnId?, fileChanges, messageIndex, snapshot?,
//!    hasSnapshot, fileCount`；
//!  - change：`path, operation, changeCount, added, removed, timestamp, diff?`（`summary=1` 去掉
//!    `diff`），按 `timestamp` 降序（稳定排序，与 V8 的 `Array.prototype.sort` 一致）。
//!
//! `/session/changes` 的 `added` / `removed` 只数 `"+ "` / `"- "` 开头的行（Node 的
//! `countMarker` 原样照抄）；聚合后的 diff 超过 40,000 个 UTF-16 码元时截断并追加
//! `"\n... [diff truncated]"`。
//!
//! 契约：`meowcode-rs/fixtures/routes-batch2/cases.json` +
//! `scripts/rust-routes-batch2-contract.mjs` + `tests/routes_batch2_contract.rs`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;

use meow_protocol::ErrorBody;
use meow_session::SessionStore;
use meow_session::json::{JsObject, JsString, JsValue};

use crate::{AppState, json_response, json_text};

const MAX_AGGREGATE_DIFF: usize = 40_000;

fn internal(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &ErrorBody::new("internal", message),
    )
}

fn current_session_file(state: &AppState) -> Option<PathBuf> {
    meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
}

fn entries_of(path: &Path) -> Option<Vec<JsValue>> {
    SessionStore::load(path)
        .ok()
        .map(|store| store.entries().to_vec())
}

fn respond(value: JsValue) -> Response {
    match value.stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => internal("failed to serialize the session projection"),
    }
}

/// `session?.currentPlan ?? null`：从末尾找最后一条 `plan` 条目。
fn current_plan(entries: &[JsValue]) -> JsValue {
    for entry in entries.iter().rev() {
        if entry
            .get("type")
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
            .as_deref()
            != Some("plan")
        {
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

/// `session?.checkpoints ?? []`：message 计数是时间线位置。
fn checkpoints(entries: &[JsValue]) -> Vec<JsValue> {
    let mut points = Vec::new();
    let mut message_count = 0.0_f64;
    for entry in entries {
        match entry
            .get("type")
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
            .as_deref()
        {
            Some("message") => {
                message_count += 1.0;
                continue;
            }
            Some("checkpoint") => {}
            _ => continue,
        }
        let mut point = JsObject::new();
        point.set("id", entry.get("id").cloned().unwrap_or(JsValue::Undefined));
        point.set(
            "timestamp",
            entry
                .get("timestamp")
                .cloned()
                .unwrap_or(JsValue::Undefined),
        );
        if entry.get("label").is_some_and(JsValue::is_truthy) {
            point.set(
                "label",
                entry.get("label").cloned().unwrap_or(JsValue::Undefined),
            );
        }
        point.set(
            "auto",
            entry.get("auto").cloned().unwrap_or(JsValue::Undefined),
        );
        if entry.get("turnId").is_some_and(JsValue::is_truthy) {
            point.set(
                "turnId",
                entry.get("turnId").cloned().unwrap_or(JsValue::Undefined),
            );
        }
        point.set(
            "fileChanges",
            entry
                .get("fileChanges")
                .cloned()
                .unwrap_or(JsValue::Undefined),
        );
        point.set("messageIndex", JsValue::Number(message_count));
        let snapshot = entry.get("snapshot");
        if let Some(snapshot) = snapshot {
            point.set("snapshot", snapshot.clone());
        }
        point.set(
            "hasSnapshot",
            JsValue::Bool(snapshot.is_some_and(JsValue::is_truthy)),
        );
        point.set(
            "fileCount",
            snapshot
                .and_then(|value| value.get("count"))
                .filter(|count| !matches!(count, JsValue::Undefined | JsValue::Null))
                .cloned()
                .unwrap_or(JsValue::Number(0.0)),
        );
        points.push(JsValue::Object(point));
    }
    points
}

struct ChangeSummary {
    path: JsString,
    operation: JsString,
    change_count: f64,
    added: f64,
    removed: f64,
    timestamp: JsString,
    diff: JsString,
}

fn js_count(count: usize) -> JsValue {
    JsValue::Number(count as f64)
}

/// `diff.split("\n").filter(line => line.startsWith(`${marker} `)).length`
fn count_marker(diff: &JsString, marker: char) -> usize {
    diff.to_string_lossy()
        .split('\n')
        .filter(|line| {
            let mut chars = line.chars();
            chars.next() == Some(marker) && chars.next() == Some(' ')
        })
        .count()
}

fn concat_diff(left: &JsString, right: &JsString) -> JsString {
    let mut units = left.units().to_vec();
    units.extend("\n\n".encode_utf16());
    units.extend_from_slice(right.units());
    JsString::new(units)
}

/// `session?.fileChanges ?? []` 的聚合视图。
fn changes(entries: &[JsValue]) -> Vec<ChangeSummary> {
    let mut order: Vec<String> = Vec::new();
    let mut by_path: HashMap<String, ChangeSummary> = HashMap::new();
    for entry in entries {
        if !matches!(
            entry
                .get("type")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .as_deref(),
            Some("file_change")
        ) {
            continue;
        }
        let (Some(path), Some(operation), Some(diff), Some(timestamp)) = (
            entry.get("path").and_then(JsValue::as_string),
            entry.get("operation").and_then(JsValue::as_string),
            entry.get("diff").and_then(JsValue::as_string),
            entry.get("timestamp").and_then(JsValue::as_string),
        ) else {
            // Node 在这里会因 `diff.split` / `timestamp.localeCompare` 抛错落到 400；
            // 正常的会话条目不会缺字段，契约不覆盖损坏条目。
            continue;
        };
        let added = count_marker(diff, '+');
        let removed = count_marker(diff, '-');
        let key = path.to_string_lossy();
        match by_path.get_mut(&key) {
            Some(existing) => {
                existing.change_count += 1.0;
                existing.added += added as f64;
                existing.removed += removed as f64;
                existing.operation = operation.clone();
                existing.timestamp = timestamp.clone();
                existing.diff = concat_diff(&existing.diff, diff);
            }
            None => {
                order.push(key.clone());
                by_path.insert(
                    key,
                    ChangeSummary {
                        path: path.clone(),
                        operation: operation.clone(),
                        change_count: 1.0,
                        added: added as f64,
                        removed: removed as f64,
                        timestamp: timestamp.clone(),
                        diff: diff.clone(),
                    },
                );
            }
        }
    }

    let mut list: Vec<ChangeSummary> = order
        .into_iter()
        .filter_map(|key| by_path.remove(&key))
        .collect();
    // Node：`b.timestamp.localeCompare(a.timestamp)`；ISO 时间戳的字典序与 localeCompare 一致。
    list.sort_by(|left, right| {
        right
            .timestamp
            .to_string_lossy()
            .cmp(&left.timestamp.to_string_lossy())
    });
    list
}

fn change_json(item: &ChangeSummary, include_diff: bool) -> JsValue {
    let mut object = JsObject::new();
    object.set("path", JsValue::String(item.path.clone()));
    object.set("operation", JsValue::String(item.operation.clone()));
    object.set("changeCount", js_count(item.change_count as usize));
    object.set("added", js_count(item.added as usize));
    object.set("removed", js_count(item.removed as usize));
    object.set("timestamp", JsValue::String(item.timestamp.clone()));
    if !include_diff {
        return JsValue::Object(object);
    }
    let diff = if item.diff.len() > MAX_AGGREGATE_DIFF {
        let mut units = item.diff.units()[..MAX_AGGREGATE_DIFF].to_vec();
        units.extend("\n... [diff truncated]".encode_utf16());
        JsString::new(units)
    } else {
        item.diff.clone()
    };
    object.set("diff", JsValue::String(diff));
    JsValue::Object(object)
}

fn response_with(key: &str, value: JsValue) -> Response {
    let mut object = JsObject::new();
    object.set(key, value);
    respond(JsValue::Object(object))
}

/// GET /session/plan → `{ plan: { steps, explanation? } | null }`
pub async fn session_plan(State(state): State<AppState>) -> Response {
    let Some(path) = current_session_file(&state) else {
        return response_with("plan", JsValue::Null);
    };
    let entries = tokio::task::spawn_blocking(move || entries_of(&path)).await;
    match entries {
        Ok(Some(entries)) => response_with("plan", current_plan(&entries)),
        Ok(None) => response_with("plan", JsValue::Null),
        Err(_) => internal("failed to read the current session"),
    }
}

/// GET /session/checkpoints → `{ checkpoints: [...] }`
pub async fn session_checkpoints(State(state): State<AppState>) -> Response {
    let Some(path) = current_session_file(&state) else {
        return response_with("checkpoints", JsValue::Array(Vec::new()));
    };
    let entries = tokio::task::spawn_blocking(move || entries_of(&path)).await;
    match entries {
        Ok(Some(entries)) => response_with("checkpoints", JsValue::Array(checkpoints(&entries))),
        Ok(None) => response_with("checkpoints", JsValue::Array(Vec::new())),
        Err(_) => internal("failed to read the current session"),
    }
}

/// GET /session/changes?summary=1 → `{ changes: [...] }`
pub async fn session_changes(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(path) = current_session_file(&state) else {
        return response_with("changes", JsValue::Array(Vec::new()));
    };
    let entries = match tokio::task::spawn_blocking(move || entries_of(&path)).await {
        Ok(Some(entries)) => entries,
        Ok(None) => return response_with("changes", JsValue::Array(Vec::new())),
        Err(_) => return internal("failed to read the current session"),
    };
    let summary_only = query.get("summary").map(String::as_str) == Some("1");
    let payload: Vec<JsValue> = changes(&entries)
        .iter()
        .map(|item| change_json(item, !summary_only))
        .collect();
    response_with("changes", JsValue::Array(payload))
}
