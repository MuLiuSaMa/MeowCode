//! 项目级审批规则：`GET` / `DELETE /approval-rules`（↔ `src/server/server.ts:3418-3454`、
//! `src/agent/approval-rules.ts` 的读写三个函数）。
//!
//! 规则落在 `<workspace>/.meowcode/approvals.json`；这两条路由只读或只删，不新增规则
//! （新增发生在审批流程里，仍由 Node 的 runtime 处理）。
//!
//! 工作区的选择照抄 Node：请求里的 `workspace` 只有命中「已知工作区」才采用，否则回落到
//! 第一个已知工作区。Node 的已知列表来自前台 + 后台 runtime 的 `current.cwd`；Rust 只有
//! `state.json` 指向的当前会话（含启动时「工作区里最近更新的会话」回落），所以后台 runtime
//! 的 cwd 不在候选里——单会话桌面端两者一致，多后台会话时会回落到当前会话（已记录为偏差）。
//!
//! 写盘格式与 Node 的 `writeRules` 逐字节一致：
//! `JSON.stringify({ version: 1, rules: rules.slice(-200) }, null, 2) + "\n"`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;

use meow_core::approval::{ApprovalDecision, ApprovalRemember};
use meow_protocol::ErrorBody;
use meow_session::RandomIds;
use meow_session::json::{JsObject, JsValue};

use crate::{AppState, json_response, json_text};

const MAX_RULES: usize = 200;

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_id() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "invalid_id",
        "Rule id is required.",
    )
}

fn no_workspace() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "no_workspace",
        "No workspace is open.",
    )
}

/// `runtime.current?.cwd`（含启动回落）。
fn current_workspace(state: &AppState) -> Option<PathBuf> {
    meow_store::active_cwd(state.inner.catalog.sessions_dir(), &state.inner.workspace)
        .map(PathBuf::from)
}

pub(crate) fn rules_file(workspace: &Path) -> PathBuf {
    workspace.join(".meowcode").join("approvals.json")
}

fn is_rule(value: &JsValue) -> bool {
    value.is_truthy()
        && value
            .get("id")
            .is_some_and(|item| item.as_string().is_some())
        && value
            .get("tool")
            .is_some_and(|item| item.as_string().is_some())
        && value
            .get("match")
            .and_then(|item| item.get("kind"))
            .is_some_and(|item| item.as_string().is_some())
        && value
            .get("match")
            .and_then(|item| item.get("value"))
            .is_some_and(|item| item.as_string().is_some())
        && value
            .get("createdAt")
            .is_some_and(|item| item.as_string().is_some())
}

/// `readApprovalRules()`：文件缺失 / 坏 JSON / `rules` 不是数组都退化成空表；
/// 合法的规则原样返回（键序就是文件里的顺序）。
pub(crate) fn read_rules(workspace: &Path) -> Vec<JsValue> {
    let Ok(text) = std::fs::read_to_string(rules_file(workspace)) else {
        return Vec::new();
    };
    let Ok(parsed) = JsValue::parse(&text) else {
        return Vec::new();
    };
    parsed
        .get("rules")
        .and_then(JsValue::as_array)
        .map(|rules| rules.iter().filter(|rule| is_rule(rule)).cloned().collect())
        .unwrap_or_default()
}

/// `writeRules()`：`JSON.stringify({version:1, rules: rules.slice(-200)}, null, 2) + "\n"`。
fn write_rules(workspace: &Path, rules: &[JsValue]) -> std::io::Result<()> {
    let start = rules.len().saturating_sub(MAX_RULES);
    let mut object = JsObject::new();
    object.set("version", JsValue::Number(1.0));
    object.set("rules", JsValue::Array(rules[start..].to_vec()));
    let text = meow_learning::stringify_pretty(&JsValue::Object(object))
        .unwrap_or_else(|| "null".to_owned());
    let mut ids = RandomIds::default();
    meow_session::atomic::write_text_atomic(&rules_file(workspace), &format!("{text}\n"), &mut ids)
}

fn rules_response(workspace: Option<&Path>, rules: Vec<JsValue>) -> JsValue {
    let mut object = JsObject::new();
    object.set(
        "workspace",
        workspace
            .map(|path| JsValue::string(path.to_string_lossy().into_owned()))
            .unwrap_or(JsValue::Null),
    );
    object.set("rules", JsValue::Array(rules));
    JsValue::Object(object)
}

fn respond(value: JsValue) -> Response {
    match value.stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => json_response(
            StatusCode::OK,
            &serde_json::json!({ "workspace": serde_json::Value::Null, "rules": [] }),
        ),
    }
}

/// `POST /approval/response`（↔ `src/server/server.ts:3384-3414`）。
///
/// body: `{ callId, approved, feedback?, remember? }`；回 `{ success: true, handled }`。
/// `handled` 表示这个 `callId` 确实在挂起表里被结算了（Node 按 runtime 级联查找，
/// Rust 只有一张进程级的表，所以等价于「找到了」）。
pub async fn approval_response(State(state): State<AppState>, body: Bytes) -> Response {
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "Invalid JSON body.",
            );
        }
    };
    let call_id = value
        .get("callId")
        .and_then(|call| call.as_str())
        .filter(|call| !call.is_empty());
    let Some(call_id) = call_id else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "callId is required.",
        );
    };
    let approved = value
        .get("approved")
        .map(|approved| approved.as_bool().unwrap_or(false))
        .unwrap_or(false);
    let feedback = value
        .get("feedback")
        .and_then(|feedback| feedback.as_str())
        .map(str::trim)
        .filter(|feedback| !feedback.is_empty())
        .map(str::to_owned);
    let remember = value
        .get("remember")
        .and_then(|remember| remember.as_str())
        .and_then(ApprovalRemember::parse);
    let decision = if approved {
        match remember {
            Some(remember) => ApprovalDecision::ApprovedWithRemember { remember },
            None => ApprovalDecision::Approved,
        }
    } else {
        ApprovalDecision::Denied { feedback }
    };
    let handled = state.approvals().resolve(call_id, decision);
    let mut object = JsObject::new();
    object.set("success", JsValue::Bool(true));
    object.set("handled", JsValue::Bool(handled));
    respond(JsValue::Object(object))
}

/// GET /approval-rules → `{ workspace, rules }`；没有当前会话时 `{ workspace: null, rules: [] }`。
pub async fn approval_rules_get(State(state): State<AppState>) -> Response {
    let Some(workspace) = current_workspace(&state) else {
        return respond(rules_response(None, Vec::new()));
    };
    let read_workspace = workspace.clone();
    let rules = tokio::task::spawn_blocking(move || read_rules(&read_workspace))
        .await
        .unwrap_or_default();
    respond(rules_response(Some(&workspace), rules))
}

/// DELETE /approval-rules?all=1：清空；否则按 `?id=` 删一条。
pub async fn approval_rules_delete(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(workspace) = current_workspace(&state) else {
        return no_workspace();
    };

    if query.get("all").map(String::as_str) == Some("1") {
        let delete_workspace = workspace.clone();
        let cleared = tokio::task::spawn_blocking(move || {
            let rules = read_rules(&delete_workspace);
            if !rules.is_empty() {
                let _ = write_rules(&delete_workspace, &[]);
            }
            rules.len()
        })
        .await
        .unwrap_or(0);
        let mut object = JsObject::new();
        object.set(
            "workspace",
            JsValue::string(workspace.to_string_lossy().into_owned()),
        );
        object.set("cleared", JsValue::Number(cleared as f64));
        return respond(JsValue::Object(object));
    }

    let Some(id) = query.get("id").filter(|id| !id.is_empty()) else {
        return invalid_id();
    };
    let id = id.clone();
    let delete_workspace = workspace.clone();
    let removed = tokio::task::spawn_blocking(move || {
        let rules = read_rules(&delete_workspace);
        let next: Vec<JsValue> = rules
            .iter()
            .filter(|rule| {
                rule.get("id")
                    .and_then(JsValue::as_string)
                    .map(|name| name.to_string_lossy())
                    != Some(id.clone())
            })
            .cloned()
            .collect();
        if next.len() == rules.len() {
            return false;
        }
        write_rules(&delete_workspace, &next).is_ok()
    })
    .await
    .unwrap_or(false);

    let mut object = JsObject::new();
    object.set(
        "workspace",
        JsValue::string(workspace.to_string_lossy().into_owned()),
    );
    object.set("removed", JsValue::Bool(removed));
    respond(JsValue::Object(object))
}
