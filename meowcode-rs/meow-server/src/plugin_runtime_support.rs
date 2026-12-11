//! `routes_plugin_runtime` 的私有辅助层：进程内运行态、JSON / 查询串小工具、描述符与
//! MCP 状态的磁盘投影。
//!
//! 拆出来的原因只有体积：路由文件要逐字对齐 9 条 Node handler，helper 混在一起会超过
//! 600 行。`#[path]` 让主线程只需要在 `lib.rs` 加一行 `pub mod routes_plugin_runtime;`。
//!
//! 每条 helper 的 Node 出处写在函数上方；语义与 `routes_plugin_registry` / `routes_plugins`
//! 保持同一口径（同一份磁盘、同一份环境变量），这样两条路由族对同一个插件树不会给出
//! 两种描述。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use axum::http::StatusCode;
use axum::response::Response;
use meow_mcp::{
    McpServerConfig, McpServerState, ServerStatus, read_mcp_config, unresolved_env_vars,
};
use meow_plugin::{
    LoadOptions, LoadedPlugins, PluginDescriptor, PluginsConfig, iso_now, load_plugins_readonly,
};
use meow_protocol::ErrorBody;
use meow_store::harness_document::{js_f64_string, node_json};
use meow_store::js::{mtime_ms, trim_js};
use serde_json::{Map, Value};

use crate::{json_response, json_text};

const UI_ERROR_LIMIT: usize = 20;

// ---------------------------------------------------------------------------
// 进程级运行态：禁用清单 + UI 错误环形缓冲
// ---------------------------------------------------------------------------

struct RuntimeState {
    /// `None` = 还没读过 `MEOWCODE_PLUGINS`（懒初始化，Node 只在启动时读一次）。
    disabled: Option<Vec<String>>,
    /// `pluginUiErrors`（`server.ts:789`）：每个插件最近 20 条。
    ui_errors: HashMap<String, Vec<Value>>,
}

fn runtime() -> &'static Mutex<RuntimeState> {
    static RUNTIME: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Mutex::new(RuntimeState {
            disabled: None,
            ui_errors: HashMap::new(),
        })
    })
}

fn lock_runtime() -> std::sync::MutexGuard<'static, RuntimeState> {
    runtime()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 当前禁用清单；首次调用读 `MEOWCODE_PLUGINS`（`server.ts:386-399`）。
pub(super) fn disabled_plugins() -> Vec<String> {
    let mut state = lock_runtime();
    state
        .disabled
        .get_or_insert_with(|| PluginsConfig::from_env().disabled)
        .clone()
}

/// `pluginSystem.setDisabled(disabled)`：只改进程内存。
pub(super) fn set_disabled(next: Vec<String>) {
    lock_runtime().disabled = Some(next);
}

/// 记录一条 UI 错误（`server.ts:3833-3836`）：`{ message, at, slot? }`，超过 20 条从头部丢。
///
/// 键序是 `message` → `at` → `slot`：Node 的 `at` 在字面量里、`slot` 是最后一个展开。
pub(super) fn push_ui_error(plugin_id: String, message: String, slot: Option<String>) {
    let mut entry = Map::new();
    entry.insert("message".to_owned(), Value::String(message));
    entry.insert("at".to_owned(), Value::String(iso_now()));
    if let Some(slot) = slot {
        entry.insert("slot".to_owned(), Value::String(slot));
    }
    let mut state = lock_runtime();
    let list = state.ui_errors.entry(plugin_id).or_default();
    list.push(Value::Object(entry));
    if list.len() > UI_ERROR_LIMIT {
        list.drain(0..list.len() - UI_ERROR_LIMIT);
    }
}

/// 环境写入串行化：`std::env::set_var` 与并发 `getenv` 有数据竞争（Rust 2024 标为 unsafe）。
pub(super) fn write_env(name: &str, value: Option<String>) {
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // SAFETY: 本进程只有本函数写这些键，且写时持有 ENV_LOCK；读方可能并发，这是 std
    // 文档承认的进程环境固有限制（Node 的 process.env 同样如此）。
    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

// ---------------------------------------------------------------------------
// 响应 / 请求小工具
// ---------------------------------------------------------------------------

pub(super) fn ok_body() -> Response {
    let mut body = Map::new();
    body.insert("ok".to_owned(), Value::Bool(true));
    json_ok(&Value::Object(body))
}

/// `sendJson`（`server.ts:438-444`）：紧凑 JSON + `node_json` 的 JS 数字 / 转义语义。
pub(super) fn json_ok(body: &Value) -> Response {
    json_text(StatusCode::OK, node_json(body, None))
}

/// `sendError`（`server.ts:446-448`）：`{ error: { code, message } }`。
pub(super) fn error_response(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

/// 外层 catch（`server.ts:5612-5615`）：任何抛出的错误 → 400 `invalid_request`。
pub(super) fn invalid_request(message: impl Into<String>) -> Response {
    error_response(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// `readJsonBody`（`server.ts:591-602`）：空体 → `{}`；坏 JSON → 抛。
pub(super) fn read_json_body(bytes: &[u8]) -> Result<Value, String> {
    if bytes.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(bytes).map_err(|error| error.to_string())
}

/// `.catch(() => ({}))`：坏 JSON 当空对象（`server.ts:3827`、`:3894`、`:4051`）。
pub(super) fn read_json_body_or_empty(bytes: &[u8]) -> Value {
    read_json_body(bytes).unwrap_or_else(|_| Value::Object(Map::new()))
}

/// `URLSearchParams.get(name)`：首次出现、`+` → 空格、坏百分号按字面保留（不抛）。
pub(super) fn query_param(raw: Option<&str>, name: &str) -> Option<String> {
    for pair in raw?.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key) == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(text: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => match (hex(bytes[index + 1]), hex(bytes[index + 2]))
            {
                (Some(high), Some(low)) => {
                    out.push(high * 16 + low);
                    index += 3;
                }
                _ => {
                    out.push(b'%');
                    index += 1;
                }
            },
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// 描述符 / MCP 状态 / JS 对象顺序
// ---------------------------------------------------------------------------

/// 与 `routes_plugin_registry` / `routes_plugins` 同一份磁盘语义；禁用清单来自运行态。
pub(super) fn load_plugins(workspace: &Path, home: &Path) -> LoadedPlugins {
    let disabled = disabled_plugins();
    let builtin_dir = std::env::var("MEOWCODE_BUILTIN_PLUGINS_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default();
    load_plugins_readonly(&LoadOptions {
        workspace,
        home_dir: home,
        builtin_dir: &builtin_dir,
        disabled: &disabled,
    })
}

/// 描述符 + `ui`（↔ `loadPlugins` 里 `detectPluginUi` / `clientDescriptor`）。
pub(super) fn descriptor_with_ui(descriptor: &PluginDescriptor) -> Value {
    let mut json = descriptor.to_json().clone();
    // `manifest.name: ""`：Node 的 `if (manifest.name)` 不写空串
    if matches!(json.get("displayName").and_then(Value::as_str), Some("")) {
        if let Value::Object(fields) = &mut json {
            fields.remove("displayName");
        }
    }
    if !descriptor.enabled() || descriptor.error().is_some() {
        return json;
    }
    let Some(plugin_dir) = descriptor.path().parent() else {
        return json;
    };
    let mut ui = Map::new();
    if meow_plugin::paths::is_file(&plugin_dir.join("ui").join("index.html")) {
        let title = plugin_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut panel = Map::new();
        panel.insert("title".to_owned(), Value::String(title));
        panel.insert("entry".to_owned(), Value::String("index.html".to_owned()));
        ui.insert("panel".to_owned(), Value::Object(panel));
    }
    if let Some(client) = descriptor
        .manifest()
        .and_then(|manifest| client_descriptor(manifest, plugin_dir))
    {
        ui.insert("client".to_owned(), client);
    }
    if !ui.is_empty() {
        if let Value::Object(fields) = &mut json {
            fields.insert("ui".to_owned(), Value::Object(ui));
        }
    }
    json
}

fn client_descriptor(manifest: &meow_plugin::PluginManifest, plugin_dir: &Path) -> Option<Value> {
    let client = manifest.client.as_deref()?;
    let entry = client.strip_prefix("ui/").unwrap_or(client);
    let permissions: Vec<Value> = manifest
        .permissions
        .iter()
        .map(|permission| Value::String(permission.as_str().to_owned()))
        .collect();
    let mut out = Map::new();
    out.insert("entry".to_owned(), Value::String(entry.to_owned()));
    out.insert("permissions".to_owned(), Value::Array(permissions));
    if let Ok(metadata) = std::fs::metadata(plugin_dir.join("ui").join(entry))
        && let (Some(modified), Some(changed)) = (mtime_ms(&metadata), ctime_ms(&metadata))
    {
        let permissions = manifest
            .permissions
            .iter()
            .map(|permission| permission.as_str())
            .collect::<Vec<_>>()
            .join(",");
        out.insert(
            "rev".to_owned(),
            Value::String(format!(
                "{entry}:{}:{}:{}:{}:{permissions}",
                js_f64_string(modified),
                js_f64_string(changed),
                metadata.len(),
                manifest.version
            )),
        );
    }
    Some(Value::Object(out))
}

#[cfg(windows)]
fn ctime_ms(metadata: &std::fs::Metadata) -> Option<f64> {
    // Windows 没有 inode change time：libuv 把 `st_ctim` 填成 `ftLastWriteTime`
    mtime_ms(metadata)
}

#[cfg(unix)]
fn ctime_ms(metadata: &std::fs::Metadata) -> Option<f64> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.ctime() as f64 * 1e3 + metadata.ctime_nsec() as f64 / 1e6)
}

/// `McpManager.statuses()` 的磁盘可确定子集（与 `routes_plugin_registry` 同一口径），
/// 外加一个可选覆盖项：`revoke` 之后 Node 无条件把该 server 置为 `needs_auth`。
pub(super) fn mcp_statuses(
    workspace: &Path,
    home: &Path,
    override_entry: Option<(&str, McpServerState)>,
) -> (Value, Value) {
    let workspace_text = workspace.to_string_lossy();
    let home_text = home.to_string_lossy();
    let read = read_mcp_config(&workspace_text, &home_text);
    let lookup = |name: &str| std::env::var(name).ok();
    let mut entries: Vec<(String, Value)> = Vec::new();
    for (name, config) in &read.servers {
        if let Some((target, state)) = &override_entry
            && name.as_str() == *target
        {
            entries.push((name.clone(), state.to_value()));
            continue;
        }
        // `start` 跳过 enabled:false，不产生状态
        if config.enabled_is_false() {
            continue;
        }
        let missing = unresolved_env_vars(config, &lookup);
        if missing.is_empty() {
            continue;
        }
        let state = McpServerState {
            status: ServerStatus::Unconfigured,
            tool_count: 0,
            error: None,
            missing_env: Some(missing),
        };
        entries.push((name.clone(), state.to_value()));
    }
    let errors = read
        .errors
        .iter()
        .map(|error| Value::String(error.clone()))
        .collect();
    (
        Value::Object(js_object_order(entries)),
        Value::Array(errors),
    )
}

/// `this.servers.get(name)`：合并 user + project 的 mcp.json，`enabled:false` 不建条目
/// （`src/plugins/mcp.ts:451-453` 的 `start`）。
pub(super) fn find_mcp_server(
    workspace: &Path,
    home: &Path,
    name: &str,
) -> Result<McpServerConfig, String> {
    let workspace_text = workspace.to_string_lossy();
    let home_text = home.to_string_lossy();
    let read = read_mcp_config(&workspace_text, &home_text);
    match read.get(name) {
        Some(config) if !config.enabled_is_false() => Ok(config.clone()),
        _ => Err(format!("unknown MCP server \"{name}\"")),
    }
}

/// `Object.entries(value)`：对象按 JS 键序、数组按下标、字符串按 UTF-16 码元。
pub(super) fn js_entries(value: Option<&Value>) -> Vec<(String, Value)> {
    match value {
        Some(Value::Object(map)) => {
            js_object_entries(map.iter().map(|(key, value)| (key.clone(), value.clone())))
        }
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(index, value)| (index.to_string(), value.clone()))
            .collect(),
        Some(Value::String(text)) => text
            .encode_utf16()
            .enumerate()
            .map(|(index, unit)| {
                (
                    index.to_string(),
                    Value::String(String::from_utf16_lossy(&[unit])),
                )
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// JS 对象枚举顺序：整数下标升序在前，其余保持插入顺序。
pub(super) fn js_object_entries(
    entries: impl IntoIterator<Item = (String, Value)>,
) -> Vec<(String, Value)> {
    let mut indexed: Vec<(u32, String, Value)> = Vec::new();
    let mut rest: Vec<(String, Value)> = Vec::new();
    for (key, value) in entries {
        match canonical_array_index(&key) {
            Some(index) => indexed.push((index, key, value)),
            None => rest.push((key, value)),
        }
    }
    indexed.sort_by_key(|(index, _, _)| *index);
    let mut out = Vec::with_capacity(indexed.len() + rest.len());
    for (_, key, value) in indexed {
        out.push((key, value));
    }
    out.extend(rest);
    out
}

fn js_object_order(entries: Vec<(String, Value)>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in js_object_entries(entries) {
        out.insert(key, value);
    }
    out
}

fn canonical_array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|value| *value < u32::MAX)
}

/// JS 的 `String(value)`（`describeMcpTarget` 的 `args.map(String)`）。
pub(super) fn js_string_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number
            .as_f64()
            .map(js_f64_string)
            .unwrap_or_else(|| number.to_string()),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".to_owned(),
        Value::Array(items) => items.iter().map(js_string_of).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `describeMcpTarget`（`marketplace.ts:307-314`）。
pub(super) fn describe_mcp_target(server: &Map<String, Value>) -> String {
    let url = server
        .get("url")
        .and_then(Value::as_str)
        .map(trim_js)
        .unwrap_or("");
    if !url.is_empty() {
        return url.to_owned();
    }
    let command = server
        .get("command")
        .and_then(Value::as_str)
        .map(trim_js)
        .unwrap_or("");
    if command.is_empty() {
        return String::new();
    }
    let args = match server.get("args") {
        Some(Value::Array(items)) => items.iter().map(js_string_of).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    };
    if args.is_empty() {
        command.to_owned()
    } else {
        format!("{command} {args}")
    }
}

/// `markerIds`（`marketplace.ts:286-304`）：文件名精确比对（Windows 大小写不敏感，
/// 所以按 readdir 的原样名字判断）。
pub(super) fn marker_ids(
    root: &Path,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    let mut market = std::collections::HashSet::new();
    let mut manual = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir(root.join(".marketplace")) else {
        return (market, manual);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if let Some(id) = stem.strip_prefix("manual-mcp-") {
            manual.insert(id.to_owned());
        } else if let Some(id) = stem.strip_prefix("mcp-") {
            market.insert(id.to_owned());
        }
    }
    (market, manual)
}

/// `ID_PATTERN = /^[a-z0-9][a-z0-9._-]*$/i`（`marketplace.ts:184`）。
pub(super) fn is_safe_mcp_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}
