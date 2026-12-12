//! 插件运行态路由（↔ `src/server/server.ts`）：
//!
//! | 路由 | Node 出处 |
//! |---|---|
//! | `GET/POST/DELETE /plugins/{id}/storage` | `server.ts:3777-3822` |
//! | `POST /plugins/{id}/ui-error` | `server.ts:3823-3839` |
//! | `POST /config/hooks` | `server.ts:3891-3913` |
//! | `POST /plugins/disabled` | `server.ts:4050-4076` |
//! | `POST /plugins/reload` | `server.ts:4077-4098` |
//! | `POST /plugins/mcp-credentials` | `server.ts:4099-4144` |
//! | `POST /plugins/mcp/authorize` | `server.ts:4145-4167` |
//! | `POST /plugins/mcp/revoke` | `server.ts:4168-4182` |
//! | `GET /marketplace/mcp/installed` | `server.ts:4556-4565` |
//!
//! `POST /plugins/{id}/rpc`（`server.ts:3740-3776`）**不迁**：它在 Node 进程内用 jiti 执行
//! 插件 JS（`pluginSystem.registry.getRpc`），Rust 没有 JS 宿主；见 handoff。
//!
//! # 运行态与 Node 的差异（必须让调用方知道）
//!
//! Node 的 `pluginSystem` 是进程内对象：`descriptors()` 是上次 `reload` 的快照，
//! `setDisabled` 只改进程内存，`mcp.statuses()` 是**连接结果**。Rust 旁路没有这层运行态：
//!
//! - 禁用清单：进程级 `RUNTIME`（`plugin_runtime_support`），首次读 `MEOWCODE_PLUGINS`；
//!   `POST /plugins/disabled` 改它，之后的每次路由都按它重扫磁盘；
//! - 描述符：每请求 `load_plugins_readonly` 重扫（与 `/plugins`、`/plugin-ui` 同一口径）；
//!   `toolNames` / `commandNames` / `hookEvents`（插件工厂产物）不出现——Rust 不执行插件；
//! - MCP 状态：只回磁盘 + 环境可确定的 `unconfigured`（见 `support::mcp_statuses`），
//!   `ready` / `failed` / `needs_auth` 的连接结果不存在。
//!
//! 因此 `POST /plugins/disabled` 与 `/plugins/reload` 的**响应体**对齐 Node，但**副作用**
//! 只作用于 Rust 进程：插件代码仍由 Node 执行，旁路不会替 Node reload（handoff 记录）。
//!
//! # 契约
//!
//! 键序、状态码、错误码与文案逐字节对齐 Node 的对象字面量与 `sendError`
//! （`server.ts:438-448`）；JSON 数字 / 转义走 `meow_store::harness_document::node_json`。
//! 已知文案偏差：无效 JSON 的报错来自 serde（Node 是 V8 的 `SyntaxError` 原文）。

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use meow_marketplace::marketplace::{Context, read_user_mcp};
use meow_mcp::config::EnvFn;
use meow_mcp::{DefaultOAuthProviderFactory, McpServerState, OAuthProviderFactory, ServerStatus};
use meow_plugin::{
    ContributionRegistry, command_roots, discover_markdown_commands, merge_commands,
};
use serde_json::{Map, Value};

use crate::AppState;
use crate::plugin_storage::PluginStorage;

#[path = "plugin_runtime_support.rs"]
mod support;

use support::{
    describe_mcp_target, descriptor_with_ui, error_response, find_mcp_server, invalid_request,
    is_safe_mcp_id, js_entries, json_ok, load_plugins, marker_ids, mcp_statuses, ok_body,
    push_ui_error, query_param, read_json_body, read_json_body_or_empty, set_disabled, write_env,
};

/// 允许热更新的 MCP 凭据 env（↔ `MCP_CREDENTIAL_ENV_NAMES`，`server.ts:618-627`）。
const MCP_CREDENTIAL_ENV_NAMES: [&str; 9] = [
    "MEOWCODE_GITHUB_TOKEN",
    "MEOWCODE_GITEE_TOKEN",
    "MEOWCODE_GITCODE_TOKEN",
    "MEOWCODE_UNDERMIND_TOKEN",
    "MEOWCODE_FIGMA_TOKEN",
    "LUCKIN_MCP_TOKEN",
    "MEOWCODE_LARK_APP_ID",
    "MEOWCODE_LARK_APP_SECRET",
    "MEOWCODE_GODOT_MCP_TOKEN",
];

const UI_ERROR_MESSAGE_CHARS: usize = 2000;
const UI_ERROR_SLOT_CHARS: usize = 200;

// ---------------------------------------------------------------------------
// GET/POST/DELETE /plugins/{id}/storage
// ---------------------------------------------------------------------------

/// 命名空间 KV（`server.ts:3777-3822`）：存在 / 启用 / `storage` 权限三项前置校验，
/// 之后真读写 [`PluginStorage`]。
pub async fn plugin_storage_get(
    State(state): State<AppState>,
    AxumPath(plugin_id): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Response {
    plugin_storage_route(state, plugin_id, Method::GET, query, Bytes::new()).await
}

pub async fn plugin_storage_post(
    State(state): State<AppState>,
    AxumPath(plugin_id): AxumPath<String>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    plugin_storage_route(state, plugin_id, Method::POST, query, body).await
}

pub async fn plugin_storage_delete(
    State(state): State<AppState>,
    AxumPath(plugin_id): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Response {
    plugin_storage_route(state, plugin_id, Method::DELETE, query, Bytes::new()).await
}

/// 三条方法共用的实现（axum 0.8 的 `Method` 不是提取器，只能按方法拆 handler）。
async fn plugin_storage_route(
    state: AppState,
    plugin_id: String,
    method: Method,
    query: Option<String>,
    body: Bytes,
) -> Response {
    let workspace = state.inner.workspace.clone();
    let home = state.inner.home_dir.clone();
    let built = tokio::task::spawn_blocking(move || {
        let loaded = load_plugins(&workspace, &home);
        let Some(descriptor) = loaded
            .descriptors
            .iter()
            .find(|descriptor| descriptor.id() == plugin_id.as_str())
        else {
            return error_response(StatusCode::NOT_FOUND, "not_found", "plugin not found");
        };
        if !descriptor.enabled() {
            return error_response(StatusCode::NOT_FOUND, "not_found", "plugin not found");
        }
        // `descriptor.manifest && !permissions.includes("storage")`：无 manifest 的旧插件全开
        if descriptor.manifest().is_some_and(|manifest| {
            !manifest
                .permissions
                .iter()
                .any(|permission| permission.as_str() == "storage")
        }) {
            return error_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                "plugin did not declare the \"storage\" permission",
            );
        }
        let mut storage = PluginStorage::open(&home, &plugin_id);
        if method == Method::GET {
            let Some(key) = query_param(query.as_deref(), "key").filter(|key| !key.is_empty())
            else {
                return invalid_request("key is required");
            };
            let mut out = Map::new();
            out.insert("ok".to_owned(), Value::Bool(true));
            // `{ ok: true, value: undefined }` 的 JSON.stringify 省略 value 键
            if let Some(value) = storage.get(&key) {
                out.insert("value".to_owned(), value);
            }
            return json_ok(&Value::Object(out));
        }
        if method == Method::DELETE {
            let Some(key) = query_param(query.as_deref(), "key").filter(|key| !key.is_empty())
            else {
                return invalid_request("key is required");
            };
            return match storage.delete(&key) {
                Ok(()) => ok_body(),
                Err(error) => invalid_request(error.to_string()),
            };
        }
        let body = match read_json_body(&body) {
            Ok(body) => body,
            Err(message) => return invalid_request(message),
        };
        let Some(key) = body
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
        else {
            return invalid_request("key is required");
        };
        // 没有 `value` 键时 Node 是 `data[key] = undefined`，写盘后该键消失
        let written = match body.get("value") {
            Some(value) => storage.set(key, value.clone()),
            None => storage.set_undefined(key),
        };
        match written {
            Ok(()) => ok_body(),
            Err(error) => invalid_request(error.to_string()),
        }
    })
    .await;
    built.unwrap_or_else(|error| invalid_request(error.to_string()))
}

// ---------------------------------------------------------------------------
// POST /plugins/{id}/ui-error
// ---------------------------------------------------------------------------

/// 只记录不阻断（`server.ts:3823-3839`）：不校验插件是否存在，也没有权限门。
pub async fn plugin_ui_error(AxumPath(plugin_id): AxumPath<String>, body: Bytes) -> Response {
    if let Some(response) = crate::routes::peer_passthrough_async(
        "POST",
        format!("/plugins/{plugin_id}/ui-error"),
        Some(body.to_vec()),
    )
    .await
    {
        return response;
    }
    let body = read_json_body_or_empty(&body);
    let message = match body
        .get("message")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        Some(text) => meow_plugin::text::slice_utf16(text, UI_ERROR_MESSAGE_CHARS),
        None => "unknown ui error".to_owned(),
    };
    let slot = body
        .get("slot")
        .and_then(Value::as_str)
        .map(|text| meow_plugin::text::slice_utf16(text, UI_ERROR_SLOT_CHARS))
        .filter(|text| !text.is_empty());

    push_ui_error(plugin_id, message, slot);
    ok_body()
}

// ---------------------------------------------------------------------------
// POST /config/hooks
// ---------------------------------------------------------------------------

/// 热更新 hooks 的两条 env（`server.ts:3891-3913`）：只写进程环境，不重启 server。
///
/// 校验顺序与 Node 一致：`runMode` 先写入环境，再校验 `includeWorkspace`——后者非法时
/// 前面的 env 已生效（Node 就是这样，不是原子操作）。
pub async fn config_hooks(body: Bytes) -> Response {
    let body = read_json_body_or_empty(&body);
    if let Some(value) = body.get("runMode") {
        match value.as_str() {
            Some(run_mode @ ("auto" | "ask")) => {
                write_env("MEOWCODE_HOOKS_RUN_MODE", Some(run_mode.to_owned()))
            }
            _ => return invalid_request("runMode must be auto or ask"),
        }
    }
    if let Some(value) = body.get("includeWorkspace") {
        let Some(include) = value.as_bool() else {
            return invalid_request("includeWorkspace must be a boolean");
        };
        write_env(
            "MEOWCODE_CC_HOOKS_SCOPE",
            Some(format!("{{\"user\":true,\"workspace\":{include}}}")),
        );
    }
    ok_body()
}

// ---------------------------------------------------------------------------
// POST /plugins/disabled、POST /plugins/reload、POST /plugins/mcp-credentials
// ---------------------------------------------------------------------------

/// 启停热更新（`server.ts:4050-4076`）：只改禁用列表并重扫，不重启 server。
pub async fn plugins_disabled(State(state): State<AppState>, body: Bytes) -> Response {
    if let Some(response) =
        crate::routes::peer_passthrough_async("POST", "/plugins/disabled", Some(body.to_vec()))
            .await
    {
        return response;
    }
    let body = read_json_body_or_empty(&body);
    let Some(items) = body.get("disabled").and_then(Value::as_array) else {
        return invalid_request("disabled must be an array");
    };
    // `filter((item): item is string => typeof item === "string" && item.trim().length > 0)`
    let next: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .filter(|item| !meow_store::js::trim_js(item).is_empty())
        .map(str::to_owned)
        .collect();
    set_disabled(next);
    let workspace = state.inner.workspace.clone();
    let home = state.inner.home_dir.clone();
    match tokio::task::spawn_blocking(move || reload_body(&workspace, &home)).await {
        Ok(body) => {
            // Node 的 reloadAfterMarketChange 末尾 `broadcast({type:"plugins_changed"})`
            crate::hooks::notify(crate::hooks::HookKind::PluginsChanged);
            json_ok(&body)
        }
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "reload_failed",
            error.to_string(),
        ),
    }
}

/// 开发期重载（`server.ts:4077-4098`）：响应体与 `/plugins/disabled` 同形（没有 `ok`）。
pub async fn plugins_reload(State(state): State<AppState>) -> Response {
    if let Some(response) =
        crate::routes::peer_passthrough_async("POST", "/plugins/reload", Some(Vec::new())).await
    {
        return response;
    }
    let workspace = state.inner.workspace.clone();
    let home = state.inner.home_dir.clone();
    match tokio::task::spawn_blocking(move || reload_body(&workspace, &home)).await {
        Ok(body) => json_ok(&body),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "reload_failed",
            error.to_string(),
        ),
    }
}

/// MCP 凭据热更新（`server.ts:4099-4144`）：白名单 env + 先全量校验再落环境。
pub async fn mcp_credentials(State(state): State<AppState>, body: Bytes) -> Response {
    if let Some(response) = crate::routes::peer_passthrough_async(
        "POST",
        "/plugins/mcp-credentials",
        Some(body.to_vec()),
    )
    .await
    {
        return response;
    }
    let body = match read_json_body(&body) {
        Ok(body) => body,
        Err(message) => return invalid_request(message),
    };
    // `Object.entries(body.env ?? {})`
    let entries = js_entries(body.get("env"));
    if entries.is_empty() {
        return invalid_request("env is required");
    }
    for (name, value) in &entries {
        if !MCP_CREDENTIAL_ENV_NAMES.contains(&name.as_str()) {
            return invalid_request(format!("unsupported credential env: {name}"));
        }
        if !value.is_null() && !value.is_string() {
            return invalid_request(format!("{name} must be a string or null"));
        }
    }
    for (name, value) in entries {
        let text = value.as_str().map(meow_store::js::trim_js).unwrap_or("");
        if text.is_empty() {
            write_env(&name, None);
        } else {
            write_env(&name, Some(text.to_owned()));
        }
    }
    let workspace = state.inner.workspace.clone();
    let home = state.inner.home_dir.clone();
    match tokio::task::spawn_blocking(move || reload_body_inner(&workspace, &home, true)).await {
        Ok(body) => json_ok(&body),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "reload_failed",
            error.to_string(),
        ),
    }
}

/// `{ plugins, errors, mcp, commands }`（`server.ts:4064-4069`、`:4087-4093`）。
fn reload_body(workspace: &Path, home: &Path) -> Value {
    reload_body_inner(workspace, home, false)
}

fn reload_body_inner(workspace: &Path, home: &Path, with_ok: bool) -> Value {
    let loaded = load_plugins(workspace, home);
    let plugins: Vec<Value> = loaded.descriptors.iter().map(descriptor_with_ui).collect();
    let errors: Vec<Value> = loaded.errors.iter().map(|error| error.to_json()).collect();
    let (mcp, _) = mcp_statuses(workspace, home, None);
    let markdown = discover_markdown_commands(&command_roots(workspace, home));
    let commands = merge_commands(&markdown, &ContributionRegistry::new());
    let mut body = Map::new();
    if with_ok {
        body.insert("ok".to_owned(), Value::Bool(true));
    }
    body.insert("plugins".to_owned(), Value::Array(plugins));
    body.insert("errors".to_owned(), Value::Array(errors));
    body.insert("mcp".to_owned(), mcp);
    body.insert("commands".to_owned(), Value::Array(commands));
    Value::Object(body)
}

// ---------------------------------------------------------------------------
// POST /plugins/mcp/authorize、POST /plugins/mcp/revoke
// ---------------------------------------------------------------------------

/// 手动 OAuth 授权（`server.ts:4145-4167`）。
///
/// 前置校验与 Node 逐字一致（未知 server / 非 HTTP server）；之后的交互式流程
/// （浏览器 + 回环回调 + 换 token）**没有迁**，`provider.prepare()` 会以 `meow-mcp`
/// 里固定的「未迁」文案失败，路由原样落 500 `authorize_failed`。
pub async fn mcp_authorize(State(state): State<AppState>, body: Bytes) -> Response {
    if let Some(response) =
        crate::routes::peer_passthrough_async("POST", "/plugins/mcp/authorize", Some(body.to_vec()))
            .await
    {
        return response;
    }
    let body = match read_json_body(&body) {
        Ok(body) => body,
        Err(message) => return invalid_request(message),
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(meow_store::js::trim_js)
        .filter(|name| !name.is_empty())
    else {
        return invalid_request("name is required");
    };
    let workspace = state.inner.workspace.clone();
    let home = state.inner.home_dir.clone();
    let home_text = home.to_string_lossy().into_owned();
    let config = match find_mcp_server(&workspace, &home, name) {
        Ok(config) => config,
        Err(message) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "authorize_failed",
                message,
            );
        }
    };
    if config.url().is_none_or(str::is_empty) {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "authorize_failed",
            format!("MCP server \"{name}\" is not an HTTP server; OAuth does not apply"),
        );
    }
    let env: EnvFn = Arc::new(|name: &str| std::env::var(name).ok());
    let factory = DefaultOAuthProviderFactory::new(env);
    let provider = match factory.create(&config, name, &home_text) {
        Ok(provider) => provider,
        Err(failure) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "authorize_failed",
                failure.message(),
            );
        }
    };
    match provider.prepare().await {
        Ok(()) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "authorize_failed",
            "MCP OAuth authorization is not available in the Rust server",
        ),
        Err(failure) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "authorize_failed",
            failure.message(),
        ),
    }
}

/// 解除授权（`server.ts:4168-4182`）：清 token 文件（`meow-mcp` 的文件层是完整迁移的），
/// 状态固定回 `needs_auth`（Node 在 teardown 后无条件写这个状态）。
pub async fn mcp_revoke(State(state): State<AppState>, body: Bytes) -> Response {
    if let Some(response) =
        crate::routes::peer_passthrough_async("POST", "/plugins/mcp/revoke", Some(body.to_vec()))
            .await
    {
        return response;
    }
    let body = match read_json_body(&body) {
        Ok(body) => body,
        Err(message) => return invalid_request(message),
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(meow_store::js::trim_js)
        .filter(|name| !name.is_empty())
    else {
        return invalid_request("name is required");
    };
    let workspace = state.inner.workspace.clone();
    let home = state.inner.home_dir.clone();
    let home_text = home.to_string_lossy().into_owned();
    let config = match find_mcp_server(&workspace, &home, name) {
        Ok(config) => config,
        Err(message) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "revoke_failed", message);
        }
    };
    if config.url().is_none_or(str::is_empty) {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "revoke_failed",
            format!("MCP server \"{name}\" is not an HTTP server; OAuth does not apply"),
        );
    }
    let env: EnvFn = Arc::new(|name: &str| std::env::var(name).ok());
    let factory = DefaultOAuthProviderFactory::new(env);
    let provider = match factory.create(&config, name, &home_text) {
        Ok(provider) => provider,
        Err(failure) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "revoke_failed",
                failure.message(),
            );
        }
    };
    if let Err(failure) = provider.clear_tokens().await {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "revoke_failed",
            failure.message(),
        );
    }
    let (mcp, _) = mcp_statuses(
        &workspace,
        &home,
        Some((
            name,
            McpServerState {
                status: ServerStatus::NeedsAuth,
                tool_count: 0,
                error: None,
                missing_env: None,
            },
        )),
    );
    let mut out = Map::new();
    out.insert("ok".to_owned(), Value::Bool(true));
    out.insert("mcp".to_owned(), mcp);
    json_ok(&Value::Object(out))
}

// ---------------------------------------------------------------------------
// GET /marketplace/mcp/installed
// ---------------------------------------------------------------------------

/// 本机已安装的全部 MCP（`server.ts:4556-4565` → `marketplace.ts:733-751`）。
///
/// 条目来自 `~/.meowcode/mcp.json` 的每个键，来源按 `.marketplace/` 标记判定；
/// 索引里没有的本地手写条目也会列出。排序是 `id.localeCompare`（ICU，稳定）。
pub async fn marketplace_mcp_installed(State(state): State<AppState>) -> Response {
    if let Some(response) =
        crate::routes::peer_passthrough_async("GET", "/marketplace/mcp/installed", None).await
    {
        return response;
    }
    let home = state.inner.home_dir.clone();
    let built = tokio::task::spawn_blocking(move || {
        let ctx = Context::new(home.clone());
        // `readUserMcp` 对坏 JSON 抛错 → `sendMarketplaceError` 的 500 `marketplace_failed`
        let config = match read_user_mcp(&ctx) {
            Ok(config) => config,
            Err(error) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "marketplace_failed",
                    error.message().to_owned(),
                );
            }
        };
        let servers = match config.get("mcpServers") {
            Some(value) if !value.is_null() => value.clone(),
            _ => Value::Object(Map::new()),
        };
        let (market, manual) = marker_ids(&home.join(".meowcode"));
        let mut entries: Vec<Value> = Vec::new();
        for (id, raw) in js_entries(Some(&servers)) {
            if !is_safe_mcp_id(&id) || id.contains("..") {
                continue;
            }
            let server = match &raw {
                Value::Object(map) => map.clone(),
                // `raw && typeof raw === "object"`：数组也算 object，但取不到键
                _ => Map::new(),
            };
            let enabled = server.get("enabled") != Some(&Value::Bool(false));
            let source = if market.contains(&id) {
                "market"
            } else if manual.contains(&id) {
                "manual"
            } else {
                "local"
            };
            let mut entry = Map::new();
            entry.insert("id".to_owned(), Value::String(id));
            entry.insert("enabled".to_owned(), Value::Bool(enabled));
            entry.insert("source".to_owned(), Value::String(source.to_owned()));
            entry.insert(
                "target".to_owned(),
                Value::String(describe_mcp_target(&server)),
            );
            entries.push(Value::Object(entry));
        }
        entries.sort_by(|left, right| {
            meow_plugin::sort::compare_locale(
                left.get("id").and_then(Value::as_str).unwrap_or_default(),
                right.get("id").and_then(Value::as_str).unwrap_or_default(),
            )
        });
        json_ok(&Value::Array(entries))
    })
    .await;
    built.unwrap_or_else(|error| invalid_request(error.to_string()))
}

// ---------------------------------------------------------------------------
// 路由表
// ---------------------------------------------------------------------------

/// 挂到主路由：Node 对方法不匹配回 404（由 `lib.rs` 的 `method_not_allowed_fallback` 兜底）。
pub fn router(_state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/plugins/{id}/storage",
            get(plugin_storage_get)
                .post(plugin_storage_post)
                .delete(plugin_storage_delete),
        )
        .route("/plugins/{id}/ui-error", post(plugin_ui_error))
        .route("/config/hooks", post(config_hooks))
        .route("/plugins/disabled", post(plugins_disabled))
        .route("/plugins/reload", post(plugins_reload))
        .route("/plugins/mcp-credentials", post(mcp_credentials))
        .route("/plugins/mcp/authorize", post(mcp_authorize))
        .route("/plugins/mcp/revoke", post(mcp_revoke))
        .route("/marketplace/mcp/installed", get(marketplace_mcp_installed))
}
