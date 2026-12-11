//! 规则文件的写路由：`PUT` / `DELETE /rules/file`。
//!
//! 挂进 `lib.rs::build` 的 `.route(...)` 由主会话统一做。成功之后要通知 Node 侧失效指令缓存
//! （`invalidateInstructions()`），走 [`crate::hooks::notify`]——失败只记日志，写操作本身已经
//! 落盘，绝不能因为通知失败而回滚。
//!
//! 与 `src/server/server.ts:5558-5609` 的两条分支逐条对齐：参数解析、校验顺序、状态码、
//! 响应体，以及「写成功才发钩子」。`routes.rs` 里那两条只读规则路由与这里的写路由共用同一套
//! `cwd` 回落规则（query/body → `state.json` 推出来的当前会话 → 配置里的 workspace）。

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use meow_protocol::ErrorBody;
use meow_store::js;
use meow_store::rules::{self, INVALID_RULE_NAME_MESSAGE};
use serde::Serialize;

use crate::hooks::{HookKind, notify};
use crate::{AppState, json_response};

/// `PUT` / `DELETE /rules/file` 的成功响应，与 Node 的 `{ success: true }` 同形。
#[derive(Serialize)]
struct RuleWriteResponse {
    success: bool,
}

/// `query.cwd?.trim() || runtime.current?.cwd || pluginsWorkspace`——与 `routes.rs` 里只读
/// 规则路由的 `resolve_rules_cwd` 是同一条规则（`routes.rs` 不许动，所以这里复刻一份）。
fn resolve_rules_cwd(state: &AppState, raw: Option<&str>) -> std::path::PathBuf {
    if let Some(value) = raw.map(js::trim_js).filter(|value| !value.is_empty()) {
        return std::path::PathBuf::from(value);
    }
    match meow_store::active_cwd(state.inner.catalog.sessions_dir(), &state.inner.workspace) {
        Some(cwd) => std::path::PathBuf::from(cwd),
        None => state.inner.workspace.clone(),
    }
}

fn invalid_name() -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_name", INVALID_RULE_NAME_MESSAGE),
    )
}

/// Node 路由链最外层的 catch-all：处理分支里抛出的任何错误都回 400 `invalid_request`。
fn invalid_request(message: impl std::fmt::Display) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.to_string()),
    )
}

fn success() -> Response {
    json_response(StatusCode::OK, &RuleWriteResponse { success: true })
}

/// `readJsonBody`：空 body 就是 `{}`；解析不了回 400（Node 回的是 V8 的 `JSON.parse` 文案，
/// 那是版本相关的，契约用例不覆盖这一支）。`null` 之后 Node 读 `body.name` 会抛 TypeError，
/// 同样落到 catch-all 的 400 `invalid_request`。
fn parse_body(body: &Bytes) -> Result<serde_json::Value, &'static str> {
    if body.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Null) => Err("Cannot read properties of null (reading 'name')"),
        Ok(value) => Ok(value),
        Err(_) => Err("invalid JSON body"),
    }
}

/// PUT /rules/file ← `{ cwd?, name, content }` → `{ success: true }`
///
/// 校验顺序照抄 Node：名字 → `content` 必须字符串 → 写盘（字节上限 / 边界 / IO 失败都回 400）
/// → 通知 Node 失效 → 200。**只有写成功才发钩子。**
pub async fn rules_file_write(State(state): State<AppState>, body: Bytes) -> Response {
    let json = match parse_body(&body) {
        Ok(value) => value,
        Err(message) => return invalid_request(message),
    };
    // `typeof body.name === "string" ? body.name.trim() : ""`
    let name = json
        .get("name")
        .and_then(|value| value.as_str())
        .map(js::trim_js)
        .unwrap_or_default()
        .to_owned();
    // `typeof body.cwd === "string" && body.cwd.trim() ? body.cwd.trim() : 当前会话 || workspace`
    let cwd = resolve_rules_cwd(
        &state,
        json.get("cwd")
            .and_then(|value| value.as_str())
            .filter(|value| !js::trim_js(value).is_empty()),
    );
    if !rules::is_valid_rule_name(&name) {
        return invalid_name();
    }
    let Some(content) = json.get("content").and_then(|value| value.as_str()) else {
        return invalid_request("content must be a string");
    };
    let content = content.to_owned();

    match tokio::task::spawn_blocking(move || rules::write_rule(&cwd, &name, &content)).await {
        Ok(Ok(())) => {
            notify(HookKind::InstructionsChanged);
            success()
        }
        Ok(Err(message)) => invalid_request(message),
        Err(error) => invalid_request(error),
    }
}

/// DELETE /rules/file?cwd=…&name=… → `{ success: true }`；文件不存在回 404。
///
/// 名字非法与删除失败都不会发钩子：盘上什么都没变，Node 的缓存不用失效。
pub async fn rules_file_delete(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let query = query.as_deref();
    let name = query_param(query, "name")
        .map(|value| js::trim_js(&value).to_owned())
        .unwrap_or_default();
    if !rules::is_valid_rule_name(&name) {
        return invalid_name();
    }
    let cwd = resolve_rules_cwd(&state, query_param(query, "cwd").as_deref());
    let for_task = name.clone();
    match tokio::task::spawn_blocking(move || rules::delete_rule(&cwd, &for_task)).await {
        Ok(Ok(true)) => {
            notify(HookKind::InstructionsChanged);
            success()
        }
        Ok(Ok(false)) => json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("not_found", format!("Rule \"{name}\" not found.")),
        ),
        Ok(Err(message)) => invalid_request(message),
        Err(error) => invalid_request(error),
    }
}

/// `URLSearchParams.get(name)` 的等价物：`+` 视为空格，百分号解码按 UTF-8（非法序列变 U+FFFD），
/// 非法转义原样保留。同名多个取第一个。与 `routes.rs` 里的同名函数同形——`routes.rs` 不许动，
/// 只能复刻。
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(&key.replace('+', " ")) == name)
                .then(|| percent_decode(&value.replace('+', " ")))
        })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_params_follow_url_search_params() {
        assert_eq!(
            query_param(Some("name=%E8%A7%84%E5%88%99+note&cwd=D%3A%2Fwork"), "name").as_deref(),
            Some("规则 note")
        );
        assert_eq!(
            query_param(Some("name=a&cwd=D%3A%2Fwork"), "cwd").as_deref(),
            Some("D:/work")
        );
        assert_eq!(query_param(Some("name"), "name").as_deref(), Some(""));
        assert_eq!(query_param(Some("name=a"), "missing"), None);
        assert_eq!(query_param(None, "name"), None);
    }

    #[test]
    fn an_empty_body_parses_as_an_empty_object_like_read_json_body() {
        let parsed = parse_body(&Bytes::new()).unwrap();
        assert!(parsed.as_object().unwrap().is_empty());
        // null 之后 Node 读 body.name 会抛 TypeError，落到 catch-all 的 400
        assert!(parse_body(&Bytes::from_static(b"null")).is_err());
        assert!(parse_body(&Bytes::from_static(b"not json")).is_err());
    }
}
