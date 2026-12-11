//! 市场的写路由：`POST /marketplace/install`、`uninstall`、`community/install`、
//! `thirdparty/install`、`manual/import`、`manual/mcp`、`manual/mcp-toggle`、`mcp/remove`。
//!
//! 对齐 `src/server/server.ts` 的八个分支（`:4235` / `:4266` / `:4341` / `:4421` / `:4474` /
//! `:4499` / `:4531` / `:4566`）。挂进 `lib.rs::build` 的 `.route(...)` 由主会话统一做，这里只
//! 提供 `State<AppState>` 形态的处理器。
//!
//! # 与 Node 的时序差异（照实实现，不发明 ack）
//!
//! Node 对 `type === "plugin"` 的安装 / 卸载是 **`await reloadAfterMarketChange()` 之后才回
//! 响应**；对 `mcp` 本来就是 fire-and-forget。Rust 侧只能发钩子帧，拿不到 Node 的重载完成
//! 信号，所以这里是：**写完盘 → 发 `PluginsChanged` 帧（该发才发）→ 回响应**。
//!
//! 后果：响应可能早于 Node 的重载完成。前端靠轮询 `/plugins` 与 `mcp.statuses()` 自愈，
//! 与 Node 的 `mcp` 分支同一套口径。
//!
//! # 钩子帧的口径（逐条对齐 Node 的 reload 条件）
//!
//! 帧只在 Node 真的会重载时才发——多发一次会让 Node 白做一遍插件重载 + 多推一条
//! `plugins_changed` SSE：
//!
//! | 路由 | 发帧条件 | Node 依据 |
//! |---|---|---|
//! | `install` / `uninstall` | `type !== "skill"` | `server.ts:4248`、`:4279` |
//! | `community/install` | `type !== "skill"` | `server.ts:4354` |
//! | `thirdparty/install` | **从不**（只装 skill） | `server.ts:4428` 直接回响应 |
//! | `manual/import` | `type !== "skill"` | `server.ts:4490` |
//! | `manual/mcp`、`manual/mcp-toggle`、`mcp/remove` | 总是 | `server.ts:4517`、`:4542`、`:4574` |
//!
//! 任何校验失败 / 404 / 409 / 上游失败 → **零帧**（盘上没变，Node 不用失效）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_marketplace::install::{CommunityInstaller, OfficialStore, ThirdPartyInstaller};
use meow_marketplace::marketplace::{Context, Error, MarketItemType};
use meow_protocol::ErrorBody;
use meow_store::js::trim_js;
use serde_json::{Map, Value};

use crate::hooks::{self, HookKind};
use crate::{AppState, json_response};

const INVALID_ID_AND_TYPE: &str = "id and type (skill|plugin|mcp) are required";
const INVALID_ID: &str = "id is required";
const INVALID_IMPORT: &str = "type (skill|plugin) and path are required";
const INVALID_MCP_SAVE: &str = "id and server object are required";
const INVALID_MCP_TOGGLE: &str = "id and enabled are required";

// ---------------------------------------------------------------------------
// POST /marketplace/install
// ---------------------------------------------------------------------------

/// `POST /marketplace/install` → `{ id, type, overwritten }`。
pub async fn marketplace_install(State(state): State<AppState>, body: Bytes) -> Response {
    let body = parse_body(&body);
    let Some(id) = trimmed_id(&body) else {
        return invalid_request(INVALID_ID_AND_TYPE);
    };
    let Some(item_type) = body
        .get("type")
        .and_then(Value::as_str)
        .and_then(MarketItemType::parse)
    else {
        return invalid_request(INVALID_ID_AND_TYPE);
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let bundles = bundles_dir();
    let result = tokio::task::spawn_blocking(move || {
        OfficialStore::new(bundles).install(&id, item_type, &ctx)
    })
    .await;
    match result {
        Ok(Ok(result)) => {
            // Node 只在 plugin / mcp 时重载；skill 装完不需要（技能目录是每请求现发现的）
            if item_type != MarketItemType::Skill {
                notify_plugins_changed();
            }
            json_response(StatusCode::OK, &result)
        }
        Ok(Err(error)) => send_marketplace_error(&error),
        Err(error) => marketplace_failed(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// POST /marketplace/uninstall
// ---------------------------------------------------------------------------

/// `POST /marketplace/uninstall` → `{ uninstalled: true }`。
pub async fn marketplace_uninstall(State(state): State<AppState>, body: Bytes) -> Response {
    let body = parse_body(&body);
    let Some(id) = trimmed_id(&body) else {
        return invalid_request(INVALID_ID_AND_TYPE);
    };
    let Some(item_type) = body
        .get("type")
        .and_then(Value::as_str)
        .and_then(MarketItemType::parse)
    else {
        return invalid_request(INVALID_ID_AND_TYPE);
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let bundles = bundles_dir();
    let result = tokio::task::spawn_blocking(move || {
        OfficialStore::new(bundles).uninstall(&id, item_type, &ctx)
    })
    .await;
    match result {
        Ok(Ok(())) => {
            if item_type != MarketItemType::Skill {
                notify_plugins_changed();
            }
            json_response(StatusCode::OK, &serde_json::json!({ "uninstalled": true }))
        }
        Ok(Err(error)) => send_marketplace_error(&error),
        Err(error) => marketplace_failed(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// POST /marketplace/community/install
// ---------------------------------------------------------------------------

/// `POST /marketplace/community/install` → `{ id, type, overwritten }`（写官方同款安装标记）。
pub async fn marketplace_community_install(State(state): State<AppState>, body: Bytes) -> Response {
    let body = parse_body(&body);
    let Some(id) = trimmed_id(&body) else {
        return invalid_request(INVALID_ID_AND_TYPE);
    };
    let Some(item_type) = body
        .get("type")
        .and_then(Value::as_str)
        .and_then(MarketItemType::parse)
    else {
        return invalid_request(INVALID_ID_AND_TYPE);
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let source = community_installer();
    match source.install(&id, item_type, &ctx).await {
        Ok(result) => {
            // Node：`if (type !== "skill") await reloadAfterMarketChange()`
            if item_type != MarketItemType::Skill {
                notify_plugins_changed();
            }
            json_response(StatusCode::OK, &result)
        }
        Err(error) => send_marketplace_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /marketplace/thirdparty/install
// ---------------------------------------------------------------------------

/// `POST /marketplace/thirdparty/install` → `{ id, type, overwritten }`（只装 skill）。
pub async fn marketplace_thirdparty_install(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let body = parse_body(&body);
    let Some(id) = trimmed_id(&body) else {
        return invalid_request(INVALID_ID);
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    match thirdparty_installer().install(&id, &ctx).await {
        // 第三方只装 skill，Node 这条路由**完全不重载**（`server.ts:4428` 直接回响应）
        Ok(result) => json_response(StatusCode::OK, &result),
        Err(error) => send_marketplace_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /marketplace/manual/import
// ---------------------------------------------------------------------------

/// `POST /marketplace/manual/import` → `{ id, type }`。
pub async fn marketplace_manual_import(State(state): State<AppState>, body: Bytes) -> Response {
    let body = parse_body(&body);
    let item_type = match body.get("type").and_then(Value::as_str) {
        Some("skill") => MarketItemType::Skill,
        Some("plugin") => MarketItemType::Plugin,
        _ => return invalid_request(INVALID_IMPORT),
    };
    let Some(source_path) = body
        .get("path")
        .and_then(Value::as_str)
        .map(|path| trim_js(path).to_owned())
        .filter(|path| !path.is_empty())
    else {
        return invalid_request(INVALID_IMPORT);
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let bundles = bundles_dir();
    let result = tokio::task::spawn_blocking(move || {
        OfficialStore::new(bundles).manual_import(item_type, &source_path, &ctx)
    })
    .await;
    match result {
        Ok(Ok(result)) => {
            // Node：`if (type !== "skill") await reloadAfterMarketChange()`
            if item_type != MarketItemType::Skill {
                notify_plugins_changed();
            }
            json_response(StatusCode::OK, &result)
        }
        Ok(Err(error)) => send_marketplace_error(&error),
        Err(error) => marketplace_failed(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// POST /marketplace/manual/mcp
// ---------------------------------------------------------------------------

/// `POST /marketplace/manual/mcp` → `{ id, overwritten }`。
pub async fn marketplace_manual_mcp(State(state): State<AppState>, body: Bytes) -> Response {
    let body = parse_body(&body);
    let Some(id) = trimmed_id(&body) else {
        return invalid_request(INVALID_MCP_SAVE);
    };
    // `!body.server || typeof body.server !== "object" || Array.isArray(body.server)`
    let server = match body.get("server") {
        Some(value @ Value::Object(_)) => value.clone(),
        _ => return invalid_request(INVALID_MCP_SAVE),
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let bundles = bundles_dir();
    let result = tokio::task::spawn_blocking(move || {
        OfficialStore::new(bundles).manual_mcp_save(&id, server, &ctx)
    })
    .await;
    match result {
        Ok(Ok(result)) => {
            notify_plugins_changed();
            json_response(StatusCode::OK, &result)
        }
        Ok(Err(error)) => send_marketplace_error(&error),
        Err(error) => marketplace_failed(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// POST /marketplace/manual/mcp-toggle
// ---------------------------------------------------------------------------

/// `POST /marketplace/manual/mcp-toggle` → `{ id, enabled }`。
pub async fn marketplace_manual_mcp_toggle(State(state): State<AppState>, body: Bytes) -> Response {
    let body = parse_body(&body);
    let Some(id) = trimmed_id(&body) else {
        return invalid_request(INVALID_MCP_TOGGLE);
    };
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return invalid_request(INVALID_MCP_TOGGLE);
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let bundles = bundles_dir();
    let result = tokio::task::spawn_blocking(move || {
        OfficialStore::new(bundles).manual_mcp_toggle(&id, enabled, &ctx)
    })
    .await;
    match result {
        Ok(Ok(result)) => {
            notify_plugins_changed();
            json_response(StatusCode::OK, &result)
        }
        Ok(Err(error)) => send_marketplace_error(&error),
        Err(error) => marketplace_failed(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// POST /marketplace/mcp/remove
// ---------------------------------------------------------------------------

/// `POST /marketplace/mcp/remove` → `{ id }`（没有市场 / 手动标记的本地条目也能删）。
pub async fn marketplace_mcp_remove(State(state): State<AppState>, body: Bytes) -> Response {
    let body = parse_body(&body);
    let Some(id) = trimmed_id(&body) else {
        return invalid_request(INVALID_ID);
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let bundles = bundles_dir();
    let for_response = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        OfficialStore::new(bundles).mcp_remove_local(&id, &ctx)
    })
    .await;
    match result {
        Ok(Ok(())) => {
            notify_plugins_changed();
            json_response(StatusCode::OK, &serde_json::json!({ "id": for_response }))
        }
        Ok(Err(error)) => send_marketplace_error(&error),
        Err(error) => marketplace_failed(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// 进程级来源（契约测试要注入桩）
// ---------------------------------------------------------------------------

static BUNDLES: OnceLock<RwLock<Option<Option<PathBuf>>>> = OnceLock::new();
static COMMUNITY: OnceLock<RwLock<Option<Arc<CommunityInstaller>>>> = OnceLock::new();
static THIRDPARTY: OnceLock<RwLock<Option<Arc<ThirdPartyInstaller>>>> = OnceLock::new();

fn bundles_cell() -> &'static RwLock<Option<Option<PathBuf>>> {
    BUNDLES.get_or_init(|| RwLock::new(None))
}

/// 换掉 bundles 目录（`Some(None)` = 「没有 bundles」）。生产路径不调用。
pub fn set_bundles_dir_override(dir: Option<Option<PathBuf>>) {
    *bundles_cell()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = dir;
}

/// `MEOWCODE_MARKETPLACE_DIR`；缺省与空串一样按「没有 bundles」处理（Node 的 `!bundlesDir`）。
fn bundles_dir() -> Option<PathBuf> {
    let override_dir = bundles_cell()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(dir) = override_dir {
        return dir;
    }
    std::env::var("MEOWCODE_MARKETPLACE_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 换掉（或清空）进程级社区安装器。契约测试每个用例都要一份全新的缓存。
pub fn install_community_installer(source: Option<CommunityInstaller>) {
    *COMMUNITY
        .get_or_init(|| RwLock::new(None))
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = source.map(Arc::new);
}

fn community_installer() -> Arc<CommunityInstaller> {
    let cell = COMMUNITY.get_or_init(|| RwLock::new(None));
    if let Some(existing) = cell
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        return Arc::clone(existing);
    }
    let mut guard = cell
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Arc::clone(existing);
    }
    let created = Arc::new(CommunityInstaller::with_default_transport());
    *guard = Some(Arc::clone(&created));
    created
}

/// 换掉（或清空）进程级第三方安装器。
pub fn install_thirdparty_installer(source: Option<ThirdPartyInstaller>) {
    *THIRDPARTY
        .get_or_init(|| RwLock::new(None))
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = source.map(Arc::new);
}

fn thirdparty_installer() -> Arc<ThirdPartyInstaller> {
    let cell = THIRDPARTY.get_or_init(|| RwLock::new(None));
    if let Some(existing) = cell
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        return Arc::clone(existing);
    }
    let mut guard = cell
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Arc::clone(existing);
    }
    // Node 的第三方源用的是全局 `fetch`（没有走 `applyProxy`），所以这里必须直连。
    let proxy = meow_marketplace::community::net::resolve_proxy_url(
        &meow_marketplace::community::net::ProxyConfig::default(),
        &|_| None,
        None,
    );
    let transport = match meow_marketplace::community::net::ReqwestTransport::new(proxy.as_deref())
    {
        Ok(transport) => {
            Arc::new(transport) as Arc<dyn meow_marketplace::community::net::Transport>
        }
        Err(_) => Arc::new(UnusableTransport),
    };
    let created = Arc::new(ThirdPartyInstaller::with_transport(transport));
    *guard = Some(Arc::clone(&created));
    created
}

struct UnusableTransport;

impl meow_marketplace::community::net::Transport for UnusableTransport {
    fn send<'a>(
        &'a self,
        _request: meow_marketplace::community::net::HttpRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<
                        meow_marketplace::community::net::HttpResponse,
                        meow_marketplace::community::net::TransportError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(meow_marketplace::community::net::TransportError::Connect(
                "the HTTP transport could not be created".to_owned(),
            ))
        })
    }
}

// ---------------------------------------------------------------------------
// 公共小工具
// ---------------------------------------------------------------------------

/// 写完盘、**回响应之前**发一帧。失败只记日志，不影响已经落盘的写操作。
fn notify_plugins_changed() {
    hooks::notify(HookKind::PluginsChanged);
}

/// `readJsonBody`：空 body 回 `{}`；解析失败也按「没有字段」处理（落到 400）。
fn parse_body(body: &Bytes) -> Value {
    if body.is_empty() {
        return Value::Object(Map::new());
    }
    serde_json::from_slice(body).unwrap_or_else(|_| Value::Object(Map::new()))
}

/// `typeof body.id === "string" && body.id.trim()` → trim 后的 id。
fn trimmed_id(body: &Value) -> Option<String> {
    body.get("id")
        .and_then(Value::as_str)
        .map(trim_js)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn invalid_request(message: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message),
    )
}

/// `sendMarketplaceError`：not_found→404、not_managed/conflict→409、其余 400；
/// 非 `MarketplaceError` 回 500 `marketplace_failed`。
fn send_marketplace_error(error: &Error) -> Response {
    match error {
        Error::Marketplace(inner) => json_response(
            StatusCode::from_u16(inner.code.http_status()).unwrap_or(StatusCode::BAD_REQUEST),
            &ErrorBody::new(inner.code.as_str(), inner.message.clone()),
        ),
        Error::Other(message) => marketplace_failed(message.clone()),
    }
}

fn marketplace_failed(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &ErrorBody::new("marketplace_failed", message),
    )
}

/// `meow-marketplace` 的 `Context` 只用 `homeDir`；这里给契约测试一个显式入口。
pub fn context_for(home_dir: &Path) -> Context {
    Context::new(home_dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_validation_matches_the_node_guards() {
        let body = parse_body(&Bytes::from_static(br#"{"id":"  demo  ","type":"skill"}"#));
        assert_eq!(trimmed_id(&body).as_deref(), Some("demo"));
        assert_eq!(
            body.get("type")
                .and_then(Value::as_str)
                .and_then(MarketItemType::parse),
            Some(MarketItemType::Skill)
        );

        // 空串 / 纯空白 / 非字符串都算「没有 id」
        for text in [
            br#"{"id":""}"#.as_slice(),
            br#"{"id":"   "}"#.as_slice(),
            br#"{"id":7}"#.as_slice(),
        ] {
            assert_eq!(trimmed_id(&parse_body(&Bytes::from_static(text))), None);
        }
        // 空 body 等价于 `{}`
        assert!(parse_body(&Bytes::new()).as_object().unwrap().is_empty());
        // 非法 JSON 也落到 400，而不是 500
        assert!(parse_body(&Bytes::from_static(b"{ not json")).is_object());
    }

    #[test]
    fn error_codes_map_to_the_node_statuses() {
        let error = Error::marketplace(meow_marketplace::marketplace::ErrorCode::NotManaged, "x");
        assert_eq!(
            send_marketplace_error(&error).status(),
            StatusCode::CONFLICT
        );
        let error = Error::marketplace(meow_marketplace::marketplace::ErrorCode::NotFound, "x");
        assert_eq!(
            send_marketplace_error(&error).status(),
            StatusCode::NOT_FOUND
        );
        let error = Error::Other("boom".to_owned());
        assert_eq!(
            send_marketplace_error(&error).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
