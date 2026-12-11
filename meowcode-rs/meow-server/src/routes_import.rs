//! 导入的只读路由：`GET /import/sources`、`POST /import/plan`。
//!
//! 挂进 `lib.rs::build` 的 `.route(...)` 由主会话统一做。`apply-one` / `apply`
//! 要动插件系统与记忆，留给 P3。
//!
//! 与 `src/server/server.ts:3941` / `:3945` 两条分支逐条对齐：两条 400 的文案、
//! `parseImportRequest` 的过滤口径（`groups` 只保留四个已知值，未知值静默丢弃），
//! 以及 plan 的响应只取 `{ group, name, key? }`。
//!
//! `planImport` 抛出去的错误在 Node 里由路由链最外层的 catch-all 兜成
//! 400 `invalid_request`（`server.ts:5612`），这里同样处理。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_import::{AppId, GroupId, ImportPlanResponse, ImportSourcesResponse};
use meow_protocol::ErrorBody;
use serde_json::{Map, Value};

use crate::{AppState, json_response};

/// 两条 400 的文案必须逐字一致（`server.ts:3948` / `:3951`）。
pub const APP_ID_MESSAGE: &str =
    "appId must be qoder / qoderintl / workbuddy / workbuddyai / zcode / opencode / dsh / codex";
pub const GROUPS_MESSAGE: &str = "groups must contain mcp / memory / skills / tasks";

fn invalid_request(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.into()),
    )
}

/// `readJsonBody`：空 body 就是 `{}`；解析不了回 400（Node 回的是 V8 的 `JSON.parse`
/// 文案，那段是版本相关的，契约用例不覆盖这一支）。
fn parse_body(body: &Bytes) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice::<Value>(body).map_err(|error| error.to_string())
}

/// `parseImportRequest`（`server.ts:142`）：`appId` 必须 `!==` 比对得上八个字符串之一，
/// 否则整个请求作废；`groups` 不是数组就当空数组，是数组就只留下四个已知值。
fn parse_import_request(body: &Value) -> Option<(AppId, Vec<GroupId>)> {
    let app_id = body
        .get("appId")
        .and_then(Value::as_str)
        .and_then(AppId::parse)?;
    let groups = match body.get("groups") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().and_then(GroupId::parse))
            .collect(),
        _ => Vec::new(),
    };
    Some((app_id, groups))
}

/// GET /import/sources → `{ sources }`
pub async fn import_sources(State(state): State<AppState>) -> Response {
    let home_dir = state.inner.home_dir.clone();
    // 探测要读盘 + 开 SQLite：放到阻塞线程池，不占异步工作线程
    let detected =
        tokio::task::spawn_blocking(move || meow_import::detect_sources(&home_dir)).await;
    match detected {
        Ok(sources) => json_response(StatusCode::OK, &ImportSourcesResponse { sources }),
        Err(error) => invalid_request(error.to_string()),
    }
}

/// POST /import/plan ← `{ appId, groups }` → `{ items: [{ group, name, key? }] }`
pub async fn import_plan(State(state): State<AppState>, body: Bytes) -> Response {
    let json = match parse_body(&body) {
        Ok(value) => value,
        Err(message) => return invalid_request(message),
    };
    // `body.appId` 在 `null` 上抛 TypeError，同样落到 catch-all 的 400
    if json.is_null() {
        return invalid_request("Cannot read properties of null (reading 'appId')");
    }
    let Some((app_id, groups)) = parse_import_request(&json) else {
        return invalid_request(APP_ID_MESSAGE);
    };
    if groups.is_empty() {
        return invalid_request(GROUPS_MESSAGE);
    }

    let home_dir = state.inner.home_dir.clone();
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let planned = tokio::task::spawn_blocking(move || {
        meow_import::plan_import(&home_dir, &sessions_dir, app_id, &groups)
    })
    .await;
    match planned {
        Ok(Ok(items)) => json_response(
            StatusCode::OK,
            &ImportPlanResponse {
                items: items.iter().map(|item| item.to_route()).collect(),
            },
        ),
        Ok(Err(error)) => invalid_request(error.message),
        Err(error) => invalid_request(error.to_string()),
    }
}
