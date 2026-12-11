//! `McpManager`：连接全部启用的 server、注册工具、状态机与生命周期串行链。
//!
//! 对齐 `src/plugins/mcp.ts` 的 `McpManager`。几个必须照抄的行为（不是设计偏好，是 Node 的现状）：
//!
//! - **生命周期串行**：`start` / `restart` / `dispose` / `authorize` 的收尾 / `revoke` 排队执行；
//!   断线重连的定时器**不**进这条链（Node 直接 `void this.connectServer(name)`）。
//! - **并发连接**：`start` / `restart` 对全部待连 server 一起 `join_all`（Node 是 `Promise.all`）；
//!   单个 server 的握手失败只落在自己的 entry 上，既不挡别的 server，也不往工具清单里写半个。
//! - **断线摘除**：连接关闭（`handleClose`）与手动 `disconnect` 都先摘工具、再清连接；
//!   之后 `callTool` 走 `client == null` 分支，文案与 Node 一致
//!   （`MCP server "<name>" is not connected.`）。
//! - **状态形状**：`statuses()` 的键序 = `servers` Map 的插入序；每项是
//!   `{ status, toolCount, error?, missingEnv? }`（`error` / `missingEnv` 只在有值时出现）。
//! - **start 是整体覆盖**：对每个启用的 server 直接 `set` 一个新 entry——旧 entry 的 client
//!   不拆、已注册的工具不摘（Node 就这么写的，别「顺手修好」）。
//! - **restart 是 diff**：只拆「被移除 / 被禁用 / 配置变了 / 凭据指纹变了」的，
//!   只连「新增 / 变化 / 此前失败且没有连接在途」的。
//! - **注册工具时先查重**：`hasDynamicTool` 命中就跳过并告警；注册结果不影响
//!   `registered` 列表（Node 是无条件 push）。
//! - **401 不是故障**：`McpAuthRequiredError` → `needs_auth`，连接期绝不自动弹浏览器。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures_util::future::BoxFuture;
use meow_providers::net::CancelToken;
use serde_json::{Map, Value};

use crate::client::{McpClient, RequestOptions};
use crate::config::{
    EnvFn, EnvLookup, McpServerConfig, expansion_fingerprint, json_equal, unresolved_env_vars,
};
use crate::content::{ToolResult, mcp_content_to_result};
use crate::errors::McpFailure;
use crate::js::{js_nullish_string, js_to_string};
use crate::oauth::{OAuthProviderFactory, default_home_dir};
use crate::registry::{DynamicTool, SideEffects, ToolContract, ToolExecutor, ToolRegistry};
use crate::schema::to_tool_definition;

/// `LIST_TOOLS_TIMEOUT_MS`
pub const LIST_TOOLS_TIMEOUT_MS: u64 = 10_000;
/// `CALL_TOOL_DEFAULT_TIMEOUT_MS`
pub const CALL_TOOL_DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// `MAX_RECONNECTS`
pub const MAX_RECONNECTS: u32 = 3;
/// `MAX_RESOURCE_TEXT_CHARS`：超过就落盘到 `.meowcode/tool-output/`。
pub const MAX_RESOURCE_TEXT_CHARS: usize = 64 * 1024;

/// 日志级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// 日志器（Node 的 `(level, ...args) => void`）。
pub type Logger = Arc<dyn Fn(LogLevel, String) + Send + Sync>;

/// `McpServerState.status`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatus {
    Connecting,
    Ready,
    Failed,
    Unconfigured,
    NeedsAuth,
}

impl ServerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Unconfigured => "unconfigured",
            Self::NeedsAuth => "needs_auth",
        }
    }
}

/// `McpServerState`：字段有无与键序都是契约。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerState {
    pub status: ServerStatus,
    pub tool_count: u64,
    pub error: Option<String>,
    pub missing_env: Option<Vec<String>>,
}

impl McpServerState {
    pub fn connecting() -> Self {
        Self {
            status: ServerStatus::Connecting,
            tool_count: 0,
            error: None,
            missing_env: None,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            status: ServerStatus::Failed,
            tool_count: 0,
            error: Some(error.into()),
            missing_env: None,
        }
    }

    /// `{ status, toolCount, error?, missingEnv? }`
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert(
            "status".to_owned(),
            Value::String(self.status.as_str().to_owned()),
        );
        out.insert("toolCount".to_owned(), Value::from(self.tool_count));
        if let Some(error) = &self.error {
            out.insert("error".to_owned(), Value::String(error.clone()));
        }
        if let Some(missing) = &self.missing_env {
            out.insert(
                "missingEnv".to_owned(),
                Value::Array(
                    missing
                        .iter()
                        .map(|name| Value::String(name.clone()))
                        .collect(),
                ),
            );
        }
        Value::Object(out)
    }
}

/// `McpClientFactory`：测试注入用。
pub trait ClientFactory: Send + Sync {
    fn create<'a>(
        &'a self,
        config: McpServerConfig,
        server_name: Option<String>,
    ) -> BoxFuture<'a, Result<Arc<dyn McpClient>, McpFailure>>;
}

struct ReconnectTimer {
    cancelled: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl ReconnectTimer {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.handle.abort();
    }
}

struct Entry {
    /// 身份标识：restart / start 换掉 entry 后，旧 client 的回调要认得出自己已经过期。
    id: u64,
    name: String,
    config: McpServerConfig,
    client: Option<Arc<dyn McpClient>>,
    state: McpServerState,
    tool_names: Vec<String>,
    reconnects: u32,
    reconnect_timer: Option<ReconnectTimer>,
    env_fingerprint: Option<String>,
}

#[derive(Default)]
struct ManagerState {
    entries: Vec<Entry>,
    disposed: bool,
    tearing_down: bool,
    log: Option<Logger>,
}

/// `McpManager`
#[derive(Clone)]
pub struct McpManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    state: std::sync::Mutex<ManagerState>,
    /// 生命周期串行链
    lifecycle: tokio::sync::Mutex<()>,
    registry: Arc<dyn ToolRegistry>,
    factory: Arc<dyn ClientFactory>,
    env: EnvFn,
    oauth: Arc<dyn OAuthProviderFactory>,
    home_dir: std::sync::Mutex<String>,
    reconnect_delays: std::sync::Mutex<Vec<u64>>,
    next_entry_id: AtomicU64,
}

/// 构造参数。
pub struct McpManagerOptions {
    pub registry: Arc<dyn ToolRegistry>,
    pub factory: Arc<dyn ClientFactory>,
    pub env: EnvFn,
    pub oauth: Arc<dyn OAuthProviderFactory>,
    pub home_dir: Option<String>,
    pub reconnect_delays: Vec<u64>,
}

impl McpManagerOptions {
    /// 常用组合：进程环境 + 默认 token 文件 OAuth + Node 的默认退避 `[1000, 4000, 16000]`。
    pub fn new(registry: Arc<dyn ToolRegistry>, factory: Arc<dyn ClientFactory>) -> Self {
        let env: EnvFn = Arc::new(|name: &str| std::env::var(name).ok());
        Self {
            registry,
            factory,
            env: env.clone(),
            oauth: Arc::new(crate::oauth::DefaultOAuthProviderFactory::new(env)),
            home_dir: None,
            reconnect_delays: vec![1_000, 4_000, 16_000],
        }
    }
}

impl McpManager {
    pub fn new(options: McpManagerOptions) -> Self {
        let home_dir = options
            .home_dir
            .unwrap_or_else(|| default_home_dir(options.env.as_ref()));
        Self {
            inner: Arc::new(ManagerInner {
                state: std::sync::Mutex::new(ManagerState::default()),
                lifecycle: tokio::sync::Mutex::new(()),
                registry: options.registry,
                factory: options.factory,
                env: options.env,
                oauth: options.oauth,
                home_dir: std::sync::Mutex::new(home_dir),
                reconnect_delays: std::sync::Mutex::new(options.reconnect_delays),
                next_entry_id: AtomicU64::new(1),
            }),
        }
    }

    /// 测试用：改重连退避（Node 的 `manager.reconnectDelays = [...]`）。
    pub fn set_reconnect_delays(&self, delays: Vec<u64>) {
        *self.inner.reconnect_delays.lock().expect("退避锁未被毒化") = delays;
    }

    fn log(&self, level: LogLevel, message: String) {
        let logger = self.inner.state.lock().expect("状态锁未被毒化").log.clone();
        if let Some(logger) = logger {
            logger(level, message);
        }
    }

    fn env_lookup(&self) -> EnvLookup<'_> {
        self.inner.env.as_ref()
    }

    /// `statuses()`：键序 = entries 插入序，值是状态的浅拷贝。
    pub fn statuses(&self) -> Value {
        let state = self.inner.state.lock().expect("状态锁未被毒化");
        let mut out = Map::new();
        for entry in &state.entries {
            out.insert(entry.name.clone(), entry.state.to_value());
        }
        Value::Object(out)
    }

    /// 单个 server 的状态（测试便捷入口）。
    pub fn status_of(&self, name: &str) -> Option<McpServerState> {
        let state = self.inner.state.lock().expect("状态锁未被毒化");
        state
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.state.clone())
    }

    /// `start(servers, logger)`
    pub async fn start(&self, servers: Vec<(String, McpServerConfig)>, logger: Option<Logger>) {
        let _guard = self.inner.lifecycle.lock().await;
        if logger.is_some() {
            self.inner.state.lock().expect("状态锁未被毒化").log = logger;
        }
        self.inner.state.lock().expect("状态锁未被毒化").disposed = false;
        for (name, config) in servers {
            if config.enabled_is_false() {
                continue;
            }
            self.replace_entry(name, config);
        }
        let names: Vec<String> = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            state
                .entries
                .iter()
                .map(|entry| entry.name.clone())
                .collect()
        };
        let mut tasks = Vec::new();
        for name in names {
            tasks.push(self.connect_server(name));
        }
        futures_util::future::join_all(tasks).await;
    }

    /// `restart(servers)`：diff 式重载。
    pub async fn restart(&self, servers: Vec<(String, McpServerConfig)>) {
        let _guard = self.inner.lifecycle.lock().await;
        self.inner.state.lock().expect("状态锁未被毒化").disposed = false;

        let existing: Vec<String> = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            state
                .entries
                .iter()
                .map(|entry| entry.name.clone())
                .collect()
        };
        for name in existing {
            let should_drop = {
                let state = self.inner.state.lock().expect("状态锁未被毒化");
                let Some(entry) = state.entries.iter().find(|entry| entry.name == name) else {
                    continue;
                };
                let next = servers
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, config)| config);
                match next {
                    None => true,
                    Some(next) => {
                        next.enabled_is_false()
                            || !json_equal(entry.config.as_value(), next.as_value())
                            || (entry.client.is_some()
                                && entry.env_fingerprint.as_deref()
                                    != Some(
                                        expansion_fingerprint(next, self.env_lookup()).as_str(),
                                    ))
                    }
                }
            };
            if should_drop {
                self.teardown_server(name.clone()).await;
                let mut state = self.inner.state.lock().expect("状态锁未被毒化");
                state.entries.retain(|entry| entry.name != name);
            }
        }

        let mut to_connect: Vec<String> = Vec::new();
        for (name, config) in servers {
            if config.enabled_is_false() {
                continue;
            }
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            match state.entries.iter_mut().find(|entry| entry.name == name) {
                None => {
                    let id = self.inner.next_entry_id.fetch_add(1, Ordering::SeqCst);
                    state.entries.push(Entry {
                        id,
                        name: name.clone(),
                        config,
                        client: None,
                        state: McpServerState::connecting(),
                        tool_names: Vec::new(),
                        reconnects: 0,
                        reconnect_timer: None,
                        env_fingerprint: None,
                    });
                    to_connect.push(name);
                }
                Some(entry) => {
                    // 此前失败 / 已断开且没有连接在途：借 reload 的机会重试
                    if entry.client.is_none() && entry.state.status != ServerStatus::Connecting {
                        entry.state = McpServerState::connecting();
                        to_connect.push(name);
                    }
                }
            }
        }

        let mut tasks = Vec::new();
        for name in to_connect {
            tasks.push(self.connect_server(name));
        }
        futures_util::future::join_all(tasks).await;
    }

    /// `dispose()`：全部断开（stdio 连带 kill 子进程），状态统一标 `failed: disposed`。
    pub async fn dispose(&self) {
        let _guard = self.inner.lifecycle.lock().await;
        {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            state.disposed = true;
            state.tearing_down = true;
        }
        let names: Vec<String> = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            state
                .entries
                .iter()
                .map(|entry| entry.name.clone())
                .collect()
        };
        let mut tasks = Vec::new();
        for name in names {
            tasks.push(self.teardown_server(name));
        }
        futures_util::future::join_all(tasks).await;
        let mut state = self.inner.state.lock().expect("状态锁未被毒化");
        state.tearing_down = false;
        for entry in &mut state.entries {
            entry.state = McpServerState::failed("disposed");
        }
    }

    /// `callTool(server, tool, input, signal)`
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        input: Value,
        cancel: Option<CancelToken>,
    ) -> ToolResult {
        let (client, timeout_ms) = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            let entry = state.entries.iter().find(|entry| entry.name == server);
            match entry.and_then(|entry| entry.client.clone()) {
                Some(client) => (
                    client,
                    entry
                        .and_then(|entry| entry.config.timeout_ms())
                        .unwrap_or(CALL_TOOL_DEFAULT_TIMEOUT_MS),
                ),
                None => {
                    return ToolResult::failed(format!(
                        "MCP server \"{server}\" is not connected."
                    ));
                }
            }
        };
        let mut params = Map::new();
        params.insert("name".to_owned(), Value::String(tool.to_owned()));
        params.insert("arguments".to_owned(), input);
        match client
            .call_tool(
                Value::Object(params),
                RequestOptions {
                    timeout_ms: Some(timeout_ms),
                    cancel,
                },
            )
            .await
        {
            Ok(result) => mcp_content_to_result(&result),
            Err(error) => ToolResult::failed(format!("MCP tool call failed: {}", error.message())),
        }
    }

    /// `listResources(server, cursor)`
    pub async fn list_resources(&self, server: &str, cursor: Option<String>) -> ToolResult {
        let (client, timeout_ms) = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            let entry = state.entries.iter().find(|entry| entry.name == server);
            let Some(entry) = entry else {
                return ToolResult::failed(format!("MCP server \"{server}\" is not connected."));
            };
            let Some(client) = entry.client.clone() else {
                return ToolResult::failed(format!("MCP server \"{server}\" is not connected."));
            };
            if !client.has_list_resources() {
                return ToolResult::failed(format!(
                    "MCP server \"{server}\" does not expose resources."
                ));
            }
            (
                client,
                entry
                    .config
                    .timeout_ms()
                    .unwrap_or(CALL_TOOL_DEFAULT_TIMEOUT_MS),
            )
        };

        let params = cursor.map(|cursor| {
            let mut map = Map::new();
            map.insert("cursor".to_owned(), Value::String(cursor));
            Value::Object(map)
        });
        let result = client
            .list_resources(params, RequestOptions::with_timeout(timeout_ms))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return ToolResult::failed(format!(
                    "MCP list_resources failed: {}",
                    error.message()
                ));
            }
        };
        let resources = result
            .get("resources")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if resources.is_empty() {
            return ToolResult::ok(format!("No resources on MCP server \"{server}\"."));
        }
        let lines: Vec<String> = resources
            .iter()
            .map(|resource| {
                let uri = js_to_string(resource.get("uri").unwrap_or(&Value::Null));
                let name = resource
                    .get("name")
                    .filter(|value| crate::js::is_truthy(value))
                    .map(js_to_string)
                    .map(|name| format!(" ({name})"))
                    .unwrap_or_default();
                let mime = resource
                    .get("mimeType")
                    .filter(|value| crate::js::is_truthy(value))
                    .map(js_to_string)
                    .map(|mime| format!(" [{mime}]"))
                    .unwrap_or_default();
                // `size !== undefined`：null 也照写（模板串会渲染成 null）
                let size = resource
                    .get("size")
                    .map(|value| format!(" {} bytes", js_to_string(value)))
                    .unwrap_or_default();
                format!("- {uri}{name}{mime}{size}")
            })
            .collect();
        let next_cursor = result
            .get("nextCursor")
            .filter(|value| crate::js::is_truthy(value))
            .map(|value| format!("\n[next cursor: {}]", js_to_string(value)))
            .unwrap_or_default();
        ToolResult::ok(format!(
            "Resources on MCP server \"{server}\" ({}):\n{}{next_cursor}",
            resources.len(),
            lines.join("\n")
        ))
    }

    /// `readResource(server, uri, workspace)`
    pub async fn read_resource(&self, server: &str, uri: &str, workspace: &str) -> ToolResult {
        let (client, timeout_ms) = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            let entry = state.entries.iter().find(|entry| entry.name == server);
            let Some(entry) = entry else {
                return ToolResult::failed(format!("MCP server \"{server}\" is not connected."));
            };
            let Some(client) = entry.client.clone() else {
                return ToolResult::failed(format!("MCP server \"{server}\" is not connected."));
            };
            if !client.has_read_resource() {
                return ToolResult::failed(format!(
                    "MCP server \"{server}\" does not expose resources."
                ));
            }
            (
                client,
                entry
                    .config
                    .timeout_ms()
                    .unwrap_or(CALL_TOOL_DEFAULT_TIMEOUT_MS),
            )
        };
        if crate::js::js_trim(uri).is_empty() {
            return ToolResult::failed("read_resource requires a non-empty uri.");
        }

        let mut params = Map::new();
        params.insert("uri".to_owned(), Value::String(uri.to_owned()));
        let result = client
            .read_resource(
                Value::Object(params),
                RequestOptions::with_timeout(timeout_ms),
            )
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return ToolResult::failed(format!(
                    "MCP read_resource failed: {}",
                    error.message()
                ));
            }
        };
        let contents = result
            .get("contents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if contents.is_empty() {
            return ToolResult::ok(format!(
                "Resource \"{uri}\" on MCP server \"{server}\" returned no contents."
            ));
        }

        let mut text_parts: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        for content in &contents {
            let content_uri = js_to_string(content.get("uri").unwrap_or(&Value::Null));
            if let Some(text) = content.get("text").and_then(Value::as_str) {
                let length = crate::js::utf16_len(text);
                if length > MAX_RESOURCE_TEXT_CHARS {
                    match crate::output::persist_tool_output(
                        workspace,
                        &format!("mcp-{server}"),
                        text,
                    ) {
                        Ok(saved) => notes.push(format!(
                            "[text resource {content_uri} saved to {saved} ({length} chars)]"
                        )),
                        Err(error) => {
                            return ToolResult::failed(format!(
                                "MCP read_resource failed: {error}"
                            ));
                        }
                    }
                } else {
                    text_parts.push(text.to_owned());
                }
                continue;
            }
            if let Some(blob) = content.get("blob").and_then(Value::as_str) {
                let bytes = crate::js::base64_decode(blob);
                match crate::output::persist_tool_output_bytes(
                    workspace,
                    &format!("mcp-{server}"),
                    &bytes,
                ) {
                    Ok(saved) => notes.push(format!(
                        "[binary resource {content_uri} saved to {saved} ({} bytes, {})]",
                        bytes.len(),
                        js_nullish_string(content.get("mimeType"), "application/octet-stream")
                    )),
                    Err(error) => {
                        return ToolResult::failed(format!("MCP read_resource failed: {error}"));
                    }
                }
            }
        }
        let output = [text_parts, notes].concat().join("\n");
        ToolResult::ok(if output.is_empty() {
            "(empty resource)".to_owned()
        } else {
            output
        })
    }

    /// `authorize(name, { force })`：手动发起 OAuth 授权。
    ///
    /// 交互式 OAuth 流程属第三档、本批次未迁：前置校验（未知 server / 非 HTTP server）照旧，
    /// 之后的 `prepare()` 会以明确的「未迁」错误失败。
    pub async fn authorize(&self, name: &str, force: bool) -> Result<(), McpFailure> {
        let config = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            let entry = state
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .ok_or_else(|| McpFailure::plain(format!("unknown MCP server \"{name}\"")))?;
            if entry.config.url().is_none_or(str::is_empty) {
                return Err(McpFailure::plain(format!(
                    "MCP server \"{name}\" is not an HTTP server; OAuth does not apply"
                )));
            }
            entry.config.clone()
        };
        let home_dir = self
            .inner
            .home_dir
            .lock()
            .expect("homeDir 锁未被毒化")
            .clone();
        let provider = self.inner.oauth.create(&config, name, &home_dir)?;
        provider.prepare().await?;
        let outcome = async {
            if force {
                provider.clear_tokens().await?;
            }
            provider.ensure_authorized().await
        }
        .await;
        provider.close().await;
        outcome?;

        let _guard = self.inner.lifecycle.lock().await;
        let Some(entry_id) = self.entry_id(name) else {
            return Ok(());
        };
        self.teardown_server(name.to_owned()).await;
        {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                entry.reconnects = 0;
                entry.state = McpServerState::connecting();
            }
        }
        self.connect_server(name.to_owned()).await;
        Ok(())
    }

    /// `revoke(name)`：清掉本机 token 并断开，状态回到 `needs_auth`。
    pub async fn revoke(&self, name: &str) -> Result<(), McpFailure> {
        let config = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            let entry = state
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .ok_or_else(|| McpFailure::plain(format!("unknown MCP server \"{name}\"")))?;
            if entry.config.url().is_none_or(str::is_empty) {
                return Err(McpFailure::plain(format!(
                    "MCP server \"{name}\" is not an HTTP server; OAuth does not apply"
                )));
            }
            entry.config.clone()
        };
        let home_dir = self
            .inner
            .home_dir
            .lock()
            .expect("homeDir 锁未被毒化")
            .clone();
        self.inner
            .oauth
            .create(&config, name, &home_dir)?
            .clear_tokens()
            .await?;

        let _guard = self.inner.lifecycle.lock().await;
        let Some(entry_id) = self.entry_id(name) else {
            return Ok(());
        };
        self.teardown_server(name.to_owned()).await;
        {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                entry.reconnects = 0;
                entry.state = McpServerState {
                    status: ServerStatus::NeedsAuth,
                    tool_count: 0,
                    error: None,
                    missing_env: None,
                };
            }
        }
        self.log(
            LogLevel::Info,
            format!("mcp server \"{name}\" authorization revoked"),
        );
        Ok(())
    }

    /// `disconnect(name)`：手动断开并摘除该 server 的工具。
    ///
    /// Node 没有公开入口（只有内部 `teardownServer`），语义取它与 `handleClose` 的摘除部分：
    /// 关连接、清重连计时器、把工具从清单移除，状态标 `failed: disconnected`，且不自动重连。
    /// 之后 `callTool` 走 `client == null` 分支，回 Node 的同款文案
    /// `MCP server "<name>" is not connected.`
    pub async fn disconnect(&self, name: &str) -> Result<(), McpFailure> {
        let _guard = self.inner.lifecycle.lock().await;
        let Some(entry_id) = self.entry_id(name) else {
            return Err(McpFailure::plain(format!("unknown MCP server \"{name}\"")));
        };
        self.teardown_server(name.to_owned()).await;
        {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                entry.reconnects = 0;
                entry.state = McpServerState::failed("disconnected");
            }
        }
        self.log(
            LogLevel::Info,
            format!("mcp server \"{name}\" disconnected"),
        );
        Ok(())
    }

    // ---- 内部 ----

    fn entry_id(&self, name: &str) -> Option<u64> {
        let state = self.inner.state.lock().expect("状态锁未被毒化");
        state
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.id)
    }

    /// `this.servers.set(name, { config, client: null, state: connecting, ... })`
    fn replace_entry(&self, name: String, config: McpServerConfig) {
        let id = self.inner.next_entry_id.fetch_add(1, Ordering::SeqCst);
        let entry = Entry {
            id,
            name: name.clone(),
            config,
            client: None,
            state: McpServerState::connecting(),
            tool_names: Vec::new(),
            reconnects: 0,
            reconnect_timer: None,
            env_fingerprint: None,
        };
        let mut state = self.inner.state.lock().expect("状态锁未被毒化");
        match state
            .entries
            .iter_mut()
            .find(|existing| existing.name == name)
        {
            // Node 的 `Map.set` 覆盖值但保留原插入位置
            Some(slot) => *slot = entry,
            None => state.entries.push(entry),
        }
    }

    async fn connect_server(&self, name: String) {
        let (entry_id, config) = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            if state.disposed {
                return;
            }
            let Some(entry) = state.entries.iter().find(|entry| entry.name == name) else {
                return;
            };
            (entry.id, entry.config.clone())
        };

        // 缺凭据（${VAR} 展开为空）不发起连接
        let missing = unresolved_env_vars(&config, self.env_lookup());
        if !missing.is_empty() {
            {
                let mut state = self.inner.state.lock().expect("状态锁未被毒化");
                if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                    entry.client = None;
                    entry.state = McpServerState {
                        status: ServerStatus::Unconfigured,
                        tool_count: 0,
                        error: None,
                        missing_env: Some(missing.clone()),
                    };
                }
            }
            self.log(
                LogLevel::Info,
                format!(
                    "mcp server \"{name}\" waiting for credentials: {}",
                    missing.join(", ")
                ),
            );
            return;
        }

        {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                entry.state = McpServerState::connecting();
            } else {
                return;
            }
        }

        let outcome = self
            .connect_and_register(name.clone(), entry_id, &config)
            .await;
        if let Err(error) = outcome {
            let message = error.message();
            // 失败前 client 可能已经挂到 entry 上（list_tools / 注册阶段才炸）：先摘干净再记状态。
            // Node 的 catch 只把 client 置 null；这里连连接一起关掉，并把可能已注册的工具注销。
            let (client, tool_names) = self.take_connection(entry_id);
            {
                let mut state = self.inner.state.lock().expect("状态锁未被毒化");
                if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                    entry.state = if error.is_auth_required() {
                        McpServerState {
                            status: ServerStatus::NeedsAuth,
                            tool_count: 0,
                            error: Some(message.clone()),
                            missing_env: None,
                        }
                    } else {
                        McpServerState::failed(message.clone())
                    };
                }
            }
            self.release_connection(&name, client, tool_names).await;
            if error.is_auth_required() {
                self.log(
                    LogLevel::Info,
                    format!("mcp server \"{name}\" needs authorization"),
                );
            } else {
                self.log(
                    LogLevel::Error,
                    format!("mcp server \"{name}\" failed: {message}"),
                );
            }
        }
    }

    async fn connect_and_register(
        &self,
        name: String,
        entry_id: u64,
        config: &McpServerConfig,
    ) -> Result<(), McpFailure> {
        let client = self
            .inner
            .factory
            .create(config.clone(), Some(name.to_owned()))
            .await?;

        // 连接期间可能已被 restart / dispose 拆掉：别再注册，关掉走人
        let stale = {
            let state = self.inner.state.lock().expect("状态锁未被毒化");
            state.disposed
                || state.tearing_down
                || !state.entries.iter().any(|entry| entry.id == entry_id)
        };
        if stale {
            client.set_on_close(None);
            client.close().await;
            return Ok(());
        }

        let inner = self.inner.clone();
        let server_name = name.to_owned();
        client.set_on_close(Some(Arc::new(move || {
            handle_close(&inner, &server_name);
        })));

        let attached = {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            match state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                Some(entry) => {
                    entry.client = Some(client.clone());
                    entry.env_fingerprint = Some(expansion_fingerprint(config, self.env_lookup()));
                    true
                }
                None => false,
            }
        };
        if !attached {
            client.set_on_close(None);
            client.close().await;
            return Ok(());
        }

        let listed = client
            .list_tools(None, RequestOptions::with_timeout(LIST_TOOLS_TIMEOUT_MS))
            .await?;
        let tools = listed
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut registered: Vec<String> = Vec::new();
        for tool in &tools {
            let tool_name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let dynamic_name = format!("mcp__{name}__{tool_name}");
            if self.inner.registry.has(&dynamic_name) {
                self.log(
                    LogLevel::Warn,
                    format!("tool \"{dynamic_name}\" already registered; skipped"),
                );
                continue;
            }
            let description = match tool.get("description").and_then(Value::as_str) {
                Some(description) => description.to_owned(),
                None => format!("(MCP tool {name}/{tool_name})"),
            };
            let definition =
                to_tool_definition(&dynamic_name, &description, tool.get("inputSchema"));
            // annotations 是服务端自述，不可全信：只有 readOnlyHint 明确为 true 才并发
            let read_only = matches!(
                tool.get("annotations")
                    .and_then(|annotations| annotations.get("readOnlyHint")),
                Some(Value::Bool(true))
            );
            let contract = ToolContract {
                read_only,
                parallel_safe: read_only,
                side_effects: if read_only {
                    SideEffects::Network
                } else {
                    SideEffects::System
                },
                timeout_ms: Some(config.timeout_ms().unwrap_or(CALL_TOOL_DEFAULT_TIMEOUT_MS)),
            };
            let weak = Arc::downgrade(&self.inner);
            let server = name.to_owned();
            let tool_for_call = tool_name.clone();
            let execute: ToolExecutor = Arc::new(
                move |input: Value,
                      _workspace: String,
                      signal: Option<CancelToken>|
                      -> BoxFuture<'static, ToolResult> {
                    let weak = weak.clone();
                    let server = server.clone();
                    let tool = tool_for_call.clone();
                    Box::pin(async move {
                        match weak.upgrade() {
                            Some(inner) => {
                                let manager = McpManager {
                                    inner: inner.clone(),
                                };
                                manager.call_tool(&server, &tool, input, signal).await
                            }
                            None => ToolResult::failed("MCP manager is gone."),
                        }
                    })
                },
            );
            // Node 是无条件 push（注册失败也不影响计数）
            let _ = self.inner.registry.register(DynamicTool {
                name: dynamic_name.clone(),
                definition,
                requires_approval: config.trust_is_false(),
                contract,
                execute,
            });
            registered.push(dynamic_name);
        }

        let has_resources = client
            .server_capabilities()
            .and_then(|capabilities| capabilities.get("resources").cloned())
            .is_some_and(|resources| crate::js::is_truthy(&resources));
        let tool_names = if has_resources {
            let mut names = registered.clone();
            names.extend(self.register_resource_tools(&name, config));
            names
        } else {
            registered.clone()
        };

        {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) {
                entry.tool_names = tool_names.clone();
                entry.state = McpServerState {
                    status: ServerStatus::Ready,
                    tool_count: tool_names.len() as u64,
                    error: None,
                    missing_env: None,
                };
            }
        }
        let extra = tool_names.len().saturating_sub(registered.len());
        let suffix = if extra > 0 {
            format!(" (+{extra} resource tools)")
        } else {
            String::new()
        };
        self.log(
            LogLevel::Info,
            format!(
                "mcp server \"{name}\" ready: {} tools{suffix}",
                registered.len()
            ),
        );
        Ok(())
    }

    /// `registerResourceTools`：注册两个 deferred 入口工具。
    fn register_resource_tools(&self, server: &str, config: &McpServerConfig) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let contract = ToolContract {
            read_only: true,
            parallel_safe: true,
            side_effects: SideEffects::Network,
            timeout_ms: Some(config.timeout_ms().unwrap_or(CALL_TOOL_DEFAULT_TIMEOUT_MS)),
        };

        let list_name = format!("mcp__{server}__list_resources");
        if !self.inner.registry.has(&list_name) {
            let mut cursor_property = Map::new();
            cursor_property.insert("type".to_owned(), Value::String("string".to_owned()));
            cursor_property.insert(
                "description".to_owned(),
                Value::String(
                    "Pagination cursor from a previous list_resources result.".to_owned(),
                ),
            );
            let mut properties = Map::new();
            properties.insert("cursor".to_owned(), Value::Object(cursor_property));
            let mut parameters = Map::new();
            parameters.insert("type".to_owned(), Value::String("object".to_owned()));
            parameters.insert("properties".to_owned(), Value::Object(properties));
            parameters.insert("additionalProperties".to_owned(), Value::Bool(false));

            let mut function = Map::new();
            function.insert("name".to_owned(), Value::String(list_name.clone()));
            function.insert(
                "description".to_owned(),
                Value::String(format!(
                    "List resources exposed by MCP server \"{server}\". Use read_resource with a uri to read one."
                )),
            );
            function.insert("parameters".to_owned(), Value::Object(parameters));
            let mut definition = Map::new();
            definition.insert("type".to_owned(), Value::String("function".to_owned()));
            definition.insert("function".to_owned(), Value::Object(function));

            let weak = Arc::downgrade(&self.inner);
            let server_name = server.to_owned();
            let execute: ToolExecutor = Arc::new(
                move |input: Value,
                      _workspace: String,
                      _signal: Option<CancelToken>|
                      -> BoxFuture<'static, ToolResult> {
                    let weak = weak.clone();
                    let server_name = server_name.clone();
                    Box::pin(async move {
                        let Some(inner) = weak.upgrade() else {
                            return ToolResult::failed("MCP manager is gone.");
                        };
                        // `String(input.cursor ?? "") || undefined`
                        let cursor = match input.get("cursor") {
                            None | Some(Value::Null) => String::new(),
                            Some(value) => js_to_string(value),
                        };
                        let cursor = if cursor.is_empty() {
                            None
                        } else {
                            Some(cursor)
                        };
                        McpManager { inner }
                            .list_resources(&server_name, cursor)
                            .await
                    })
                },
            );
            if self
                .inner
                .registry
                .register(DynamicTool {
                    name: list_name.clone(),
                    definition: Value::Object(definition),
                    requires_approval: config.trust_is_false(),
                    contract: contract.clone(),
                    execute,
                })
                .is_ok()
            {
                names.push(list_name);
            }
        }

        let read_name = format!("mcp__{server}__read_resource");
        if !self.inner.registry.has(&read_name) {
            let mut uri_property = Map::new();
            uri_property.insert("type".to_owned(), Value::String("string".to_owned()));
            uri_property.insert(
                "description".to_owned(),
                Value::String("Resource uri from list_resources.".to_owned()),
            );
            let mut properties = Map::new();
            properties.insert("uri".to_owned(), Value::Object(uri_property));
            let mut parameters = Map::new();
            parameters.insert("type".to_owned(), Value::String("object".to_owned()));
            parameters.insert("properties".to_owned(), Value::Object(properties));
            parameters.insert(
                "required".to_owned(),
                Value::Array(vec![Value::String("uri".to_owned())]),
            );
            parameters.insert("additionalProperties".to_owned(), Value::Bool(false));

            let mut function = Map::new();
            function.insert("name".to_owned(), Value::String(read_name.clone()));
            function.insert(
                "description".to_owned(),
                Value::String(format!(
                    "Read one resource from MCP server \"{server}\" by uri. Text is returned inline; large or binary resources are saved under .meowcode/tool-output/ and the path is returned."
                )),
            );
            function.insert("parameters".to_owned(), Value::Object(parameters));
            let mut definition = Map::new();
            definition.insert("type".to_owned(), Value::String("function".to_owned()));
            definition.insert("function".to_owned(), Value::Object(function));

            let weak = Arc::downgrade(&self.inner);
            let server_name = server.to_owned();
            let execute: ToolExecutor = Arc::new(
                move |input: Value,
                      workspace: String,
                      _signal: Option<CancelToken>|
                      -> BoxFuture<'static, ToolResult> {
                    let weak = weak.clone();
                    let server_name = server_name.clone();
                    Box::pin(async move {
                        let Some(inner) = weak.upgrade() else {
                            return ToolResult::failed("MCP manager is gone.");
                        };
                        // `String(input.uri ?? "")`
                        let uri = match input.get("uri") {
                            None | Some(Value::Null) => String::new(),
                            Some(value) => js_to_string(value),
                        };
                        McpManager { inner }
                            .read_resource(&server_name, &uri, &workspace)
                            .await
                    })
                },
            );
            if self
                .inner
                .registry
                .register(DynamicTool {
                    name: read_name.clone(),
                    definition: Value::Object(definition),
                    requires_approval: config.trust_is_false(),
                    contract,
                    execute,
                })
                .is_ok()
            {
                names.push(read_name);
            }
        }

        names
    }

    /// `teardownServer(name)`：摘工具 + 清重连计时器 + 关连接（3s 兜底）。
    async fn teardown_server(&self, name: String) {
        let (client, tool_names, timer) = {
            let mut state = self.inner.state.lock().expect("状态锁未被毒化");
            let Some(entry) = state.entries.iter_mut().find(|entry| entry.name == name) else {
                return;
            };
            let timer = entry.reconnect_timer.take();
            let tool_names = std::mem::take(&mut entry.tool_names);
            let client = entry.client.take();
            (client, tool_names, timer)
        };
        if let Some(timer) = timer {
            timer.cancel();
        }
        self.release_connection(&name, client, tool_names).await;
    }

    /// 把 entry 上的连接与工具名取下来；关闭 / 注销由调用方接着做。
    fn take_connection(&self, entry_id: u64) -> (Option<Arc<dyn McpClient>>, Vec<String>) {
        let mut state = self.inner.state.lock().expect("状态锁未被毒化");
        let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == entry_id) else {
            return (None, Vec::new());
        };
        let client = entry.client.take();
        let tool_names = std::mem::take(&mut entry.tool_names);
        (client, tool_names)
    }

    /// 摘工具 + 关连接（3s 兜底）：预期内的关闭不触发重连。
    async fn release_connection(
        &self,
        name: &str,
        client: Option<Arc<dyn McpClient>>,
        tool_names: Vec<String>,
    ) {
        // 先摘工具再关连接：close() 同步触发回调时也看不到半截清单
        for tool_name in &tool_names {
            self.inner.registry.unregister(tool_name);
        }
        let Some(client) = client else {
            return;
        };
        client.set_on_close(None);
        let closed =
            tokio::time::timeout(std::time::Duration::from_millis(3000), client.close()).await;
        if closed.is_err() {
            self.log(
                LogLevel::Warn,
                format!("mcp client \"{name}\" close did not finish in time; ignoring"),
            );
        }
    }
}

/// `handleClose(name)`：摘工具、指数退避重连、超限标 failed。
///
/// 注意：Node 的重连定时器**不**走生命周期串行链。
fn handle_close(inner: &Arc<ManagerInner>, name: &str) {
    let (delay, attempt) = {
        let mut state = inner.state.lock().expect("状态锁未被毒化");
        if state.disposed || state.tearing_down {
            return;
        }
        let Some(entry) = state.entries.iter_mut().find(|entry| entry.name == name) else {
            return;
        };
        let tool_names = std::mem::take(&mut entry.tool_names);
        for tool_name in &tool_names {
            inner.registry.unregister(tool_name);
        }
        entry.client = None;
        let attempts = entry.reconnects;
        if attempts >= MAX_RECONNECTS {
            entry.state = McpServerState::failed("connection lost; reconnect attempts exhausted");
            let logger = state.log.clone();
            drop(state);
            if let Some(logger) = logger {
                logger(
                    LogLevel::Error,
                    format!(
                        "mcp server \"{name}\" marked failed after {attempts} reconnect attempts"
                    ),
                );
            }
            return;
        }
        let delays = inner
            .reconnect_delays
            .lock()
            .expect("退避锁未被毒化")
            .clone();
        let delay = delays
            .get(attempts as usize)
            .or_else(|| delays.last())
            .copied()
            .unwrap_or(1000);
        entry.reconnects = attempts + 1;
        entry.state = McpServerState::connecting();
        (delay, attempts + 1)
    };

    let logger = inner.state.lock().expect("状态锁未被毒化").log.clone();
    if let Some(logger) = logger {
        logger(
            LogLevel::Warn,
            format!("mcp server \"{name}\" disconnected; reconnect #{attempt} in {delay}ms"),
        );
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_for_task = cancelled.clone();
    let inner_for_task = inner.clone();
    let name_for_task = name.to_owned();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        if cancelled_for_task.load(Ordering::SeqCst) {
            return;
        }
        {
            let mut state = inner_for_task.state.lock().expect("状态锁未被毒化");
            if let Some(entry) = state
                .entries
                .iter_mut()
                .find(|entry| entry.name == name_for_task)
            {
                entry.reconnect_timer = None;
            }
        }
        let manager = McpManager {
            inner: inner_for_task,
        };
        manager.connect_server(name_for_task.clone()).await;
    });

    let mut state = inner.state.lock().expect("状态锁未被毒化");
    if let Some(entry) = state.entries.iter_mut().find(|entry| entry.name == name) {
        if let Some(previous) = entry.reconnect_timer.take() {
            previous.cancel();
        }
        entry.reconnect_timer = Some(ReconnectTimer { cancelled, handle });
    }
}
