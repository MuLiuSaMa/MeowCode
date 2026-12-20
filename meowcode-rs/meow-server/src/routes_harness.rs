//! 架构图的写路由：`GET`/`PUT /harness`、`POST /harness/create`、`POST /harness/rename`。
//!
//! 每条路由的参数解析、状态码、响应体都与 `src/server/server.ts` 里对应的分支逐条对齐；
//! 契约测试（`tests/harness_contract.rs`）拿 Node 录制的响应与请求后的文件树做比对。
//!
//! 挂进 `lib.rs::build` 的 `.route(...)` 由主会话统一做；这里只提供 `State<AppState>` 形态的
//! 处理器。`routes.rs` 里的 `query_param` / `resolve_harness_workspace` 是私有的，
//! 这里按同一套语义各写一份（两边都是「Node 的 `URLSearchParams` + `state.json` 推当前会话」）。
//!
//! 落盘与响应都走 `harness_document::node_json`（`JSON.stringify` 的逐字节复刻）：
//! 键序与数字写法是契约，serde_json 的序列化器会在 `40.0` / `1e21` 上分叉。

use std::path::PathBuf;

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use meow_protocol::ErrorBody;
use serde_json::{Map, Value};

use meow_store::harness::{current_agent_profile, is_architecture_id, is_builtin_id};
use meow_store::harness_document::{
    self, builtin_seed, js_string_of, load_document, node_json, profile_prompt,
};
use meow_store::js;

use crate::hooks::{HookKind, notify};
use crate::{AppState, json_response, json_text};

const NO_SESSION_MESSAGE: &str = "No active session; pass ?workspace=.";
const WORKSPACE_REQUIRED_MESSAGE: &str = "workspace or an active session is required.";
const DOCUMENT_REQUIRED_MESSAGE: &str = "document must be a harness JSON object.";

// ---------------------------------------------------------------------------
// 处理器
// ---------------------------------------------------------------------------

/// GET /harness?workspace=…&profile=…&seed=1 → `{ workspace, profile, document, agentPrompt }`
pub async fn harness_get(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let query = query.as_deref();
    let Some(workspace) = resolve_workspace(&state, query_param(query, "workspace").as_deref())
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("no_session", NO_SESSION_MESSAGE),
        );
    };
    let raw_profile = query_param(query, "profile");
    if let Some(raw) = &raw_profile
        && !is_architecture_id(raw)
    {
        return invalid_request(format!(
            "profile must be a builtin tier or an architecture id, got {raw}"
        ));
    }
    let seed = query_param(query, "seed").as_deref() == Some("1");

    let built = tokio::task::spawn_blocking(move || {
        let response_workspace = workspace.to_string_lossy().into_owned();
        let current = current_agent_profile(state.inner.catalog.sessions_dir());
        let profile = raw_profile.unwrap_or_else(|| current.clone());
        let document = if seed {
            // seed=1：返回内置种子（编辑器「重置为内置架构」，不读磁盘）；自定义架构回标准种子
            builtin_seed(if is_builtin_id(&profile) {
                &profile
            } else {
                "standard"
            })
        } else {
            load_document(&workspace, &profile)
        };
        // 主 Agent 节点没写提示词时，编辑器用这份档位默认值预填
        let override_prompt = root_agent_prompt(&document);
        let base_profile = if is_builtin_id(&profile) {
            profile.clone()
        } else {
            current
        };
        let agent_prompt = override_prompt.unwrap_or_else(|| profile_prompt(&base_profile));

        let mut body = Map::new();
        body.insert("workspace".to_owned(), Value::String(response_workspace));
        body.insert("profile".to_owned(), Value::String(profile));
        body.insert("document".to_owned(), document);
        body.insert("agentPrompt".to_owned(), Value::String(agent_prompt));
        node_json(&Value::Object(body), None)
    })
    .await;

    match built {
        Ok(body) => json_text(StatusCode::OK, body),
        Err(error) => invalid_request(error),
    }
}

/// PUT /harness ← `{ workspace?, profile?, document }` → `{ workspace, profile, saved: true }`
pub async fn harness_put(State(state): State<AppState>, body: Bytes) -> Response {
    let body = match parse_body(&body, "workspace") {
        Ok(body) => body,
        Err(message) => return invalid_request(message),
    };
    let workspace = match body_workspace(&state, &body) {
        Ok(Some(workspace)) => workspace,
        Ok(None) => return invalid_request(WORKSPACE_REQUIRED_MESSAGE),
        Err(message) => return invalid_request(message),
    };
    if let Some(profile) = body.get("profile")
        && !profile.as_str().is_some_and(is_architecture_id)
    {
        return invalid_request(format!(
            "profile must be a builtin tier or an architecture id, got {}",
            js_string_of(Some(profile))
        ));
    }
    // `!body.document || typeof body.document !== "object"`：数组算对象（交给校验去拒）
    let Some(document) = body
        .get("document")
        .filter(|value| value.is_object() || value.is_array())
    else {
        return invalid_request(DOCUMENT_REQUIRED_MESSAGE);
    };
    let document = document.clone();
    let requested_profile = body
        .get("profile")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let response_workspace = workspace.to_string_lossy().into_owned();
    let saved = tokio::task::spawn_blocking(move || {
        let current = current_agent_profile(state.inner.catalog.sessions_dir());
        let profile = requested_profile.unwrap_or_else(|| current.clone());
        let result = harness_document::save_document(&workspace, &document, &profile)?;
        Ok::<_, String>((profile, current, result))
    })
    .await;

    let (profile, current, result) = match saved {
        Ok(Ok(saved)) => saved,
        Ok(Err(message)) => return invalid_request(message),
        Err(error) => return invalid_request(error),
    };
    if !result.valid {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new("invalid_harness", result.errors.join("\n")),
        );
    }
    // 只有保存的是当前档位的图才需要重载；notice=true：下一回合追加 in-history 提醒
    if profile == current {
        notify(HookKind::HarnessChanged);
    }

    let mut body = Map::new();
    body.insert("workspace".to_owned(), Value::String(response_workspace));
    body.insert("profile".to_owned(), Value::String(profile));
    body.insert("saved".to_owned(), Value::Bool(true));
    json_text(StatusCode::OK, node_json(&Value::Object(body), None))
}

/// POST /harness/create ← `{ workspace?, name?, cloneFrom? }` → 201 `{ workspace, id, name, document }`
pub async fn harness_create(State(state): State<AppState>, body: Bytes) -> Response {
    let body = match parse_body(&body, "workspace") {
        Ok(body) => body,
        Err(message) => return invalid_request(message),
    };
    let workspace = match body_workspace(&state, &body) {
        Ok(Some(workspace)) => workspace,
        Ok(None) => return invalid_request(WORKSPACE_REQUIRED_MESSAGE),
        Err(message) => return invalid_request(message),
    };
    if let Some(clone_from) = body.get("cloneFrom")
        && !clone_from.as_str().is_some_and(is_architecture_id)
    {
        return invalid_request(format!(
            "invalid cloneFrom: {}",
            js_string_of(Some(clone_from))
        ));
    }
    let name = body.get("name").cloned();
    let clone_from = body.get("cloneFrom").cloned();

    let response_workspace = workspace.to_string_lossy().into_owned();
    let created = tokio::task::spawn_blocking(move || {
        harness_document::create_architecture(&workspace, name.as_ref(), clone_from.as_ref())
    })
    .await;

    let created = match created {
        Ok(Ok(created)) => created,
        Ok(Err(message)) => return invalid_request(message),
        Err(error) => return invalid_request(error),
    };

    let mut body = Map::new();
    body.insert("workspace".to_owned(), Value::String(response_workspace));
    body.insert("id".to_owned(), Value::String(created.id));
    body.insert("name".to_owned(), Value::String(created.name));
    body.insert("document".to_owned(), created.document);
    json_text(StatusCode::CREATED, node_json(&Value::Object(body), None))
}

/// POST /harness/rename ← `{ workspace?, id, name? }` → `{ workspace, id, renamed: true }`
pub async fn harness_rename(State(state): State<AppState>, body: Bytes) -> Response {
    let body = match parse_body(&body, "workspace") {
        Ok(body) => body,
        Err(message) => return invalid_request(message),
    };
    let workspace = match body_workspace(&state, &body) {
        Ok(Some(workspace)) => workspace,
        Ok(None) => return invalid_request(WORKSPACE_REQUIRED_MESSAGE),
        Err(message) => return invalid_request(message),
    };
    // `!body.id || !isHarnessArchitectureId(body.id)`：两条分支回的都是 `String(body.id)`，
    // 所以只要不是合法的架构 id 就够了（缺省时是 `undefined`）。
    let raw_id = body.get("id");
    let Some(Value::String(id)) =
        raw_id.filter(|value| value.as_str().is_some_and(is_architecture_id))
    else {
        return invalid_request(format!("invalid id: {}", js_string_of(raw_id)));
    };
    if is_builtin_id(id) {
        return invalid_request("builtin architectures cannot be renamed.");
    }
    let id = id.clone();
    let name = body.get("name").cloned();
    let for_task = id.clone();

    let response_workspace = workspace.to_string_lossy().into_owned();
    let renamed = tokio::task::spawn_blocking(move || {
        harness_document::rename_architecture(&workspace, &for_task, name.as_ref())
    })
    .await;

    match renamed {
        Ok(Ok(true)) => {
            let mut body = Map::new();
            body.insert("workspace".to_owned(), Value::String(response_workspace));
            body.insert("id".to_owned(), Value::String(id));
            body.insert("renamed".to_owned(), Value::Bool(true));
            json_text(StatusCode::OK, node_json(&Value::Object(body), None))
        }
        Ok(Ok(false)) => json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("not_found", format!("architecture {id} not found.")),
        ),
        Ok(Err(message)) => invalid_request(message),
        Err(error) => invalid_request(error),
    }
}

// ---------------------------------------------------------------------------
// 参数解析
// ---------------------------------------------------------------------------

/// Node 路由链最外层的 catch-all：处理分支里抛出的任何错误都回 400 `invalid_request` + 错误文本。
fn invalid_request(message: impl std::fmt::Display) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.to_string()),
    )
}

/// `readJsonBody`：空 body 是 `{}`；JSON 解析失败在 Node 里是 V8 的 SyntaxError 文本
/// （`Unexpected token 'x', ...`），那串文本 Rust 复刻不了，这里只回同状态码 + 同样的 code。
fn parse_body(body: &Bytes, first_property: &str) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let parsed: Value = serde_json::from_slice(body).map_err(|_| "invalid JSON body".to_owned())?;
    if parsed.is_null() {
        // `body.workspace` 在 null 上取属性：TypeError
        return Err(format!(
            "Cannot read properties of null (reading '{first_property}')"
        ));
    }
    Ok(parsed)
}

/// `(body.workspace ?? "").trim() || runtime.current?.cwd`。
///
/// `Ok(None)` = 两层都取不到（路由回 400 / 404）；`Err` = `workspace` 不是字符串时 Node 抛的
/// TypeError 文本。
fn body_workspace(state: &AppState, body: &Value) -> Result<Option<PathBuf>, String> {
    let raw = match body.get("workspace") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => {
            return Err("(body.workspace ?? \"\").trim is not a function".to_owned());
        }
    };
    Ok(resolve_workspace(state, Some(&raw)))
}

/// `query.workspace?.trim() || runtime.current?.cwd`——**没有**第三层兜底，取不到就是 None。
fn resolve_workspace(state: &AppState, raw: Option<&str>) -> Option<PathBuf> {
    if let Some(value) = raw.map(js::trim_js).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(value));
    }
    meow_store::active_cwd(state.inner.catalog.sessions_dir(), &state.inner.workspace)
        .map(PathBuf::from)
}

/// `deriveAgentPrompt`：根 agent 节点（优先 `main`，否则第一个 `agent`）的 `data.systemPrompt`；
/// 非空字符串才用（trim 之后），否则回档位提示词。
pub(crate) fn root_agent_prompt(document: &Value) -> Option<String> {
    let nodes = document.get("nodes")?.as_array()?;
    let is_agent = |node: &&Value| node.get("type").and_then(Value::as_str) == Some("agent");
    let root = nodes
        .iter()
        .find(|node| is_agent(node) && node.get("id").and_then(Value::as_str) == Some("main"))
        .or_else(|| nodes.iter().find(is_agent))?;
    let prompt = root.get("data")?.get("systemPrompt")?.as_str()?;
    let trimmed = js::trim_js(prompt);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// `URLSearchParams.get(name)` 的等价物（同 `routes.rs`）：`+` 视为空格，百分号解码按 UTF-8，
/// 非法转义原样保留，同名多个取第一个。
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
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn query_params_follow_url_search_params() {
        let query = "workspace=D%3A%2Fwork&profile=&seed=1";
        assert_eq!(
            query_param(Some(query), "workspace").as_deref(),
            Some("D:/work")
        );
        assert_eq!(query_param(Some(query), "profile").as_deref(), Some(""));
        assert_eq!(query_param(Some(query), "seed").as_deref(), Some("1"));
        assert_eq!(query_param(Some(query), "missing"), None);
        assert_eq!(query_param(None, "seed"), None);
    }

    #[test]
    fn root_prompt_override_is_trimmed_and_blank_falls_back() {
        let document = json!({
            "nodes": [
                { "id": "main", "type": "agent", "data": { "name": "主", "systemPrompt": "  自定义  " } }
            ]
        });
        assert_eq!(root_agent_prompt(&document).as_deref(), Some("自定义"));
        let blank = json!({
            "nodes": [{ "id": "main", "type": "agent", "data": { "name": "主", "systemPrompt": "   " } }]
        });
        assert_eq!(root_agent_prompt(&blank), None);
        let none = json!({ "nodes": [{ "id": "r", "type": "role", "data": { "name": "角色" } }] });
        assert_eq!(root_agent_prompt(&none), None);
        let not_a_string = json!({
            "nodes": [{ "id": "main", "type": "agent", "data": { "name": "主", "systemPrompt": 5 } }]
        });
        assert_eq!(root_agent_prompt(&not_a_string), None);
        let reordered = json!({
            "nodes": [
                { "id": "lane", "type": "agent", "data": { "systemPrompt": "lane" } },
                { "id": "main", "type": "agent", "data": { "systemPrompt": "main" } }
            ]
        });
        assert_eq!(root_agent_prompt(&reordered).as_deref(), Some("main"));
    }

    #[test]
    fn string_conversion_matches_the_template_literal() {
        assert_eq!(js_string_of(None), "undefined");
        assert_eq!(js_string_of(Some(&json!(null))), "null");
        assert_eq!(js_string_of(Some(&json!(5))), "5");
        assert_eq!(js_string_of(Some(&json!(1.5))), "1.5");
        assert_eq!(js_string_of(Some(&json!("Bad Name"))), "Bad Name");
        assert_eq!(js_string_of(Some(&json!([1, 2]))), "1,2");
        assert_eq!(js_string_of(Some(&json!({}))), "[object Object]");
    }

    #[test]
    fn an_empty_body_parses_as_an_empty_object() {
        assert_eq!(parse_body(&Bytes::new(), "workspace").unwrap(), json!({}));
        assert_eq!(
            parse_body(&Bytes::from_static(b"null"), "workspace").unwrap_err(),
            "Cannot read properties of null (reading 'workspace')"
        );
        assert_eq!(
            parse_body(&Bytes::from_static(b"{"), "id").unwrap_err(),
            "invalid JSON body"
        );
    }
}
