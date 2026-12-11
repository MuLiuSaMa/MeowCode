//! 导入的写路由：`POST /import/apply-one`、`POST /import/apply`。
//!
//! 挂进 `lib.rs::build` 的 `.route(...)` 由主会话统一做。与 `src/server/server.ts:3962` /
//! `:4001` 两条分支逐条对齐：校验顺序、两条 400 的文案、apply-one「重新跑一次 plan 定位
//! 该项，找不到就回 skipped」的口径，以及写完之后的两个失效通知。
//!
//! # 与 Node 的时序差异（照实实现，不发明协议）
//!
//! Node 侧 `await reloadAfterMcpChange()` / `invalidateInstructions()` 是**同步等完才回
//! 响应**；Rust 这边拿不到 Node 的完成信号，只能 fire-and-forget：
//!
//! ```text
//! 写完盘 → 发帧（hooks::notify）→ 立刻回响应
//! ```
//!
//! 契约测试（`tests/import_write_contract.rs`）把「发了哪些帧、按什么顺序」钉死，
//! 不去断言 Node 侧的完成时机——那需要 ack / 等待机制，属于还没定的协议。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_import::apply::{apply_import, apply_import_item};
use meow_import::{AppId, GroupId, ImportPlanItem};
use meow_protocol::ErrorBody;
use serde_json::{Map, Value};

use crate::hooks::{HookKind, notify};
use crate::routes_import::APP_ID_MESSAGE;
use crate::{AppState, json_response};

/// `apply-one` 的 group 校验文案（`server.ts:3973`）。
pub const GROUP_MESSAGE: &str = "group must be mcp / memory / skills / tasks";
/// `apply-one` 的 name 校验文案（`server.ts:3977`）。
pub const NAME_MESSAGE: &str = "name is required";
/// `apply` 的合并校验文案（`server.ts:4005`）。
pub const APPLY_MESSAGE: &str = "invalid appId or groups";

fn invalid_request(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.into()),
    )
}

/// `readJsonBody`：空 body 就是 `{}`；解析不了回 400（Node 回的是 V8 的 `JSON.parse`
/// 文案，那是版本相关的，契约用例不覆盖这一支）。
fn parse_body(body: &Bytes) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice::<Value>(body).map_err(|error| error.to_string())
}

/// `parseImportRequest`（`server.ts:142`）：`groups` 不是数组就当空数组，是数组就只留下
/// 四个已知值（未知值静默丢弃）。
fn parse_groups(body: &Value) -> Vec<GroupId> {
    match body.get("groups") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().and_then(GroupId::parse))
            .collect(),
        _ => Vec::new(),
    }
}

/// POST /import/apply-one ← `{ appId, group, name, key? }` → `{ status }`
///
/// 校验顺序照抄 Node：`appId`（八个之一）→ `group`（四个之一）→ `name` 必须非空字符串。
/// 之后**重新解析一次 plan** 定位该项：不存在（已导入 / 已消失）按 `skipped` 处理。
pub async fn import_apply_one(State(state): State<AppState>, body: Bytes) -> Response {
    let json = match parse_body(&body) {
        Ok(value) => value,
        Err(message) => return invalid_request(message),
    };
    // `body.appId` 在 `null` 上抛 TypeError，同样落到 catch-all 的 400
    if json.is_null() {
        return invalid_request("Cannot read properties of null (reading 'appId')");
    }
    let Some(app_id) = json
        .get("appId")
        .and_then(Value::as_str)
        .and_then(AppId::parse)
    else {
        return invalid_request(APP_ID_MESSAGE);
    };
    let Some(group) = json
        .get("group")
        .and_then(Value::as_str)
        .and_then(GroupId::parse)
    else {
        return invalid_request(GROUP_MESSAGE);
    };
    let Some(name) = json
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return invalid_request(NAME_MESSAGE);
    };
    let name = name.to_owned();
    // `typeof body.key === "string" ? entry.key === body.key : entry.name === body.name`
    let key = json.get("key").and_then(Value::as_str).map(str::to_owned);

    let home_dir = state.inner.home_dir.clone();
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let workspace = state.inner.workspace.clone();

    let applied = tokio::task::spawn_blocking(move || {
        apply_one(
            &home_dir,
            &sessions_dir,
            &workspace,
            app_id,
            group,
            &name,
            key.as_deref(),
        )
    })
    .await;

    match applied {
        Ok(Ok(Some(result))) => {
            // 成功且 group === "mcp" → Node `await reloadAfterMcpChange()`
            if result.status == "imported" && group == GroupId::Mcp {
                notify(HookKind::PluginsChanged);
            }
            // group === "skills" 且没失败 → Node `invalidateInstructions()`
            if group == GroupId::Skills && result.status != "failed" {
                notify(HookKind::InstructionsChanged);
            }
            json_response(StatusCode::OK, &result)
        }
        // plan 里已经没有这一项（已导入 / 已消失）
        Ok(Ok(None)) => json_response(StatusCode::OK, &SkippedOnly { status: "skipped" }),
        // `planImport` 抛出去的错误：Node 的路由链最外层 catch-all 兜成 400 `invalid_request`
        Ok(Err(message)) => invalid_request(message),
        Err(error) => invalid_request(error.to_string()),
    }
}

#[derive(serde::Serialize)]
struct SkippedOnly {
    status: &'static str,
}

/// 重新跑一次 plan 定位该项，再 apply。`Ok(None)` = plan 里已经没有这一项。
fn apply_one(
    home_dir: &std::path::Path,
    sessions_dir: &std::path::Path,
    cwd: &std::path::Path,
    app_id: AppId,
    group: GroupId,
    name: &str,
    key: Option<&str>,
) -> Result<Option<meow_import::apply::ImportItemResult>, String> {
    let items = meow_import::plan_import(home_dir, sessions_dir, app_id, &[group])
        .map_err(|error| error.message)?;
    let item: Option<&ImportPlanItem> = items.iter().find(|entry| {
        entry.group == group.as_str()
            && match key {
                Some(key) => entry.key.as_deref() == Some(key),
                None => entry.name == name,
            }
    });
    let Some(item) = item else {
        return Ok(None);
    };
    Ok(Some(apply_import_item(
        home_dir,
        sessions_dir,
        cwd,
        app_id,
        item,
    )))
}

/// POST /import/apply ← `{ appId, groups }` → 导入报告
///
/// `!parsed || parsed.groups.length === 0` 合成一条 400（与 plan 的两条分开）。
pub async fn import_apply(State(state): State<AppState>, body: Bytes) -> Response {
    let json = match parse_body(&body) {
        Ok(value) => value,
        Err(message) => return invalid_request(message),
    };
    if json.is_null() {
        return invalid_request("Cannot read properties of null (reading 'appId')");
    }
    let Some(app_id) = json
        .get("appId")
        .and_then(Value::as_str)
        .and_then(AppId::parse)
    else {
        return invalid_request(APPLY_MESSAGE);
    };
    let groups = parse_groups(&json);
    if groups.is_empty() {
        return invalid_request(APPLY_MESSAGE);
    }

    let home_dir = state.inner.home_dir.clone();
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let workspace = state.inner.workspace.clone();

    let applied = tokio::task::spawn_blocking(move || {
        apply_import(&home_dir, &sessions_dir, &workspace, app_id, &groups)
    })
    .await;

    match applied {
        Ok(Ok(report)) => {
            if report.mcp_changed {
                notify(HookKind::PluginsChanged);
            }
            let skills_imported = report
                .groups
                .iter()
                .find(|group| group.id == GroupId::Skills.as_str())
                .map(|group| group.imported.len())
                .unwrap_or(0);
            if skills_imported > 0 {
                notify(HookKind::InstructionsChanged);
            }
            json_response(StatusCode::OK, &report)
        }
        Ok(Err(error)) => invalid_request(error.message),
        Err(error) => invalid_request(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_hundred_messages_are_verbatim() {
        assert_eq!(GROUP_MESSAGE, "group must be mcp / memory / skills / tasks");
        assert_eq!(NAME_MESSAGE, "name is required");
        assert_eq!(APPLY_MESSAGE, "invalid appId or groups");
        assert_eq!(
            APP_ID_MESSAGE,
            "appId must be qoder / qoderintl / workbuddy / workbuddyai / zcode / opencode / dsh / codex"
        );
    }

    #[test]
    fn groups_keep_only_the_four_known_values() {
        let body = serde_json::json!({ "groups": ["mcp", "nope", "tasks", 3] });
        assert_eq!(parse_groups(&body), vec![GroupId::Mcp, GroupId::Tasks]);
        assert!(parse_groups(&serde_json::json!({})).is_empty());
        assert!(parse_groups(&serde_json::json!({ "groups": "mcp" })).is_empty());
    }

    #[test]
    fn an_empty_body_parses_as_an_empty_object_like_read_json_body() {
        let parsed = parse_body(&Bytes::new()).unwrap();
        assert!(parsed.as_object().unwrap().is_empty());
        assert!(parse_body(&Bytes::from_static(b"not json")).is_err());
    }
}
