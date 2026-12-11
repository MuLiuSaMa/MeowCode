//! 宿主侧插件 / Claude Code hooks 路由。
//!
//! 目前接管 `GET /hooks/config`（↔ `src/server/server.ts:3917`）：Claude Code settings 的
//! 三层读取（user / project / local）与设置页摘要。整条链只依赖磁盘与环境变量
//! （`MEOWCODE_CC_HOOKS_HOME` / `MEOWCODE_CC_HOOKS_SCOPE` / `MEOWCODE_HOOKS_RUN_MODE` /
//! `MEOWCODE_PLUGINS`），不碰 Node 的插件系统内存态。
//!
//! 以及 `/plugin-ui/<id>/<path>`（↔ `server.ts:3844-3887`）：插件 iframe 面板的静态资源。
//! Node 从 `pluginSystem.descriptors()` 里取插件的入口路径与 `ui` 标志，这里用同一份磁盘语义
//! （`meow_plugin::load_plugins_readonly`）重建：发现 → manifest 校验 → 启用状态 → 面板探测。
//!
//! # 为什么 `/plugins/*` 的其余路由不在这里
//!
//! | 路由 | 为什么不能只靠磁盘 |
//! |---|---|
//! | `GET /plugins` | descriptors 的 `toolNames` / `commandNames` / `hookEvents` 来自 jiti 执行插件；`mcp` 是连接状态、`commands` 含代码式命令 |
//! | `POST /plugins/disabled` | 禁用列表只存 Node 进程内存（desktop 另写自己的 settings.json，经 `MEOWCODE_PLUGINS` 注入）；Rust 改不动 Node 的运行期状态 |
//! | `POST /plugins/reload` | 回包与副作用都是 `pluginSystem.reload()` 的内存态 |
//! | `POST /plugins/mcp-credentials` | 只写 `process.env` 并重连 MCP |
//! | `POST /plugins/mcp/{authorize,revoke}` | MCP 连接表 + 交互式 OAuth |
//! | `GET /marketplace/mine`、`GET /marketplace/mcp/installed` | join `pluginSystem.descriptors()` / `mcp.statuses()`（侧车路由表也刻意把它们留在 Node） |
//! | `GET/POST/DELETE /plugins/<id>/storage` | 落盘本身可复刻（见 `meow-plugin::install`），但侧车路由表只做精确路径匹配，带 id 的路径不会被转发 |
//!
//! # 契约
//!
//! `meowcode-rs/fixtures/plugins/` 的用例由 Node 真实服务端录制
//! （`node scripts/rust-plugins-contract.mjs record`），`tests/plugins.rs` 逐条重放。
//! 键序、缺省值、排序与错误文案都按 Node 的输出逐字节对齐；`JSON.stringify` 的数字/转义
//! 走 `meow_store::harness_document::node_json`。

use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use meow_plugin::{
    LoadOptions, extension_of, is_file, is_inside, load_plugins_readonly, resolve_from,
};
use meow_protocol::ErrorBody;
use meow_store::harness_document::node_json;
use meow_store::js::{is_js_space, utf16_len};
use serde_json::{Map, Value};

use crate::{AppState, json_response, json_text};

/// Claude Code 事件名 → 已桥接事件，顺序即设置页的展示顺序（↔ `CLAUDE_EVENTS`）。
const CLAUDE_EVENTS: [&str; 11] = [
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "UserPromptSubmit",
    "Stop",
    "SubagentStop",
    "SessionStart",
    "SessionEnd",
    "SubagentStart",
    "PreCompact",
    "PostCompact",
];

const DEFAULT_TIMEOUT: f64 = 60.0;
const CLAUDE_CODE_HOOKS_ID: &str = "claude-code-hooks";

// ---------------------------------------------------------------------------
// GET /hooks/config
// ---------------------------------------------------------------------------

/// `GET /hooks/config` → `{ enabled, error?, runMode, scope, files, events, totalCommands, unsupportedEvents }`。
pub async fn hooks_config(State(state): State<AppState>) -> Response {
    let workspace = state.inner.workspace.clone();
    let body = tokio::task::spawn_blocking(move || build_hooks_config(&workspace))
        .await
        .unwrap_or_else(|error| {
            let mut map = Map::new();
            map.insert(
                "error".to_owned(),
                Value::String(format!("hooks config task failed: {error}")),
            );
            Value::Object(map)
        });
    json_text(StatusCode::OK, node_json(&body, None))
}

fn build_hooks_config(workspace: &Path) -> Value {
    let scope = parse_hooks_scope(env_text("MEOWCODE_CC_HOOKS_SCOPE").as_deref());
    let run_mode = if env_text("MEOWCODE_HOOKS_RUN_MODE").as_deref() == Some("ask") {
        "ask"
    } else {
        "auto"
    };
    // 与 Node 的 `MEOWCODE_CC_HOOKS_HOME || os.homedir()` 一致：`||` 把空串也一起回落。
    let hooks_home = env_text("MEOWCODE_CC_HOOKS_HOME")
        .filter(|text| !text.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_home_dir);

    let layers = read_layers(&hooks_home, workspace);
    let summary = summarize(&layers, &scope, run_mode);

    let mut body = Map::new();
    body.insert(
        "enabled".to_owned(),
        Value::Bool(
            !disabled_plugins()
                .iter()
                .any(|id| id == CLAUDE_CODE_HOOKS_ID),
        ),
    );
    for (key, value) in summary {
        body.insert(key, value);
    }
    Value::Object(body)
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Node 的 `os.homedir()`：Windows 读 `USERPROFILE`，其它平台读 `HOME`。
fn default_home_dir() -> PathBuf {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// `MEOWCODE_PLUGINS={"disabled":[...]}`：解析失败按空清单（Node 只打一行日志）。
fn disabled_plugins() -> Vec<String> {
    let Some(raw) = env_text("MEOWCODE_PLUGINS").filter(|text| !text.is_empty()) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(items) = parsed.get("disabled").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .filter(|item| !item.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HooksLayerName {
    User,
    Project,
    Local,
}

impl HooksLayerName {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HooksScope {
    user: bool,
    workspace: bool,
}

impl HooksScope {
    fn allows(self, layer: HooksLayerName) -> bool {
        match layer {
            HooksLayerName::User => self.user,
            _ => self.workspace,
        }
    }

    fn to_json(self) -> Value {
        let mut map = Map::new();
        map.insert("user".to_owned(), Value::Bool(self.user));
        map.insert("workspace".to_owned(), Value::Bool(self.workspace));
        Value::Object(map)
    }
}

/// `parseHooksScope`：缺省 `{ user: true, workspace: false }`；坏 JSON 同样回落。
fn parse_hooks_scope(raw: Option<&str>) -> HooksScope {
    let fallback = HooksScope {
        user: true,
        workspace: false,
    };
    let Some(raw) = raw.filter(|text| !text.is_empty()) else {
        return fallback;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return fallback;
    };
    HooksScope {
        user: parsed.get("user").and_then(Value::as_bool) != Some(false),
        workspace: parsed.get("workspace").and_then(Value::as_bool) == Some(true),
    }
}

struct Layer {
    name: HooksLayerName,
    path: String,
    exists: bool,
    error: Option<String>,
    hooks: Option<Value>,
}

/// `settingsLayers`：user 层在 hooks home，project / local 在工作区；一次读三份。
fn read_layers(hooks_home: &Path, workspace: &Path) -> Vec<Layer> {
    let specs = [
        (
            HooksLayerName::User,
            join_display(hooks_home, ".claude/settings.json"),
        ),
        (
            HooksLayerName::Project,
            join_display(workspace, ".claude/settings.json"),
        ),
        (
            HooksLayerName::Local,
            join_display(workspace, ".claude/settings.local.json"),
        ),
    ];
    specs
        .into_iter()
        .map(|(name, path)| {
            let (exists, hooks, error) = read_settings_file(Path::new(&path));
            Layer {
                name,
                path,
                exists,
                error,
                hooks,
            }
        })
        .collect()
}

/// `readSettingsFile`：不存在 → `{ exists:false }`；解析失败 → `exists:true` + V8 文案；
/// 其它读失败 → `exists:false` + 错误文本（Node 的 `error.message`）。
fn read_settings_file(file: &Path) -> (bool, Option<Value>, Option<String>) {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (false, None, None);
        }
        Err(error) => return (false, None, Some(io_error_message(&error, file))),
    };
    let text = String::from_utf8_lossy(&bytes);
    match json_parse(&text) {
        Ok(Value::Object(map)) => {
            let hooks = map.get("hooks").filter(|value| is_truthy(value)).cloned();
            (true, hooks, None)
        }
        Ok(_) => (true, None, None),
        Err(message) => (true, None, Some(message)),
    }
}

/// Node 的 `EACCES: permission denied, open '<path>'` 形态。只用于真实读盘异常。
fn io_error_message(error: &std::io::Error, file: &Path) -> String {
    let code = match error.kind() {
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::NotFound => "ENOENT",
        _ => "EIO",
    };
    format!(
        "{code}: {}, open '{}'",
        io_error_text(error),
        file.display()
    )
}

fn io_error_text(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.split_once(" (os error ") {
        Some((message, _)) => message.to_owned(),
        None => text,
    }
}

/// `JSON.parse`：成功路径与 `serde_json` 相同；错误文案尽量复刻 V8
/// （`Unexpected end of JSON input` / `Unexpected token …` / `Unexpected non-whitespace …`）。
fn json_parse(text: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => Ok(value),
        Err(error) => Err(v8_json_error(text, &error)),
    }
}

fn v8_json_error(text: &str, error: &serde_json::Error) -> String {
    let message = error.to_string();
    if text.chars().all(is_js_space) || error.is_eof() || message.contains("EOF while parsing") {
        return "Unexpected end of JSON input".to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let position = error
        .column()
        .saturating_sub(1)
        .min(chars.len().saturating_sub(1));
    if message.starts_with("trailing characters") {
        let (line, column) = line_column(&chars, position);
        return format!(
            "Unexpected non-whitespace character after JSON at position {position} (line {line} column {column})"
        );
    }
    // 结构性错误：serde 的措辞与 V8 不同，按 V8 原文改写（位置两边一致）。
    if let Some(prefix) = v8_structural_prefix(&message) {
        let (line, column) = line_column(&chars, position);
        return format!("{prefix} in JSON at position {position} (line {line} column {column})");
    }
    let start = position.saturating_sub(10);
    let snippet: String = chars[start..=position].iter().collect();
    let ellipsis = if start > 0 { "..." } else { "" };
    let character = chars.get(position).copied().unwrap_or('\u{FFFD}');
    format!("Unexpected token '{character}', {ellipsis}\"{snippet}\" is not valid JSON")
}

/// serde 的结构性错误 → V8 的原文前缀。没列出的落回 `Unexpected token`。
fn v8_structural_prefix(message: &str) -> Option<&'static str> {
    if message.starts_with("key must be a string") {
        Some("Expected property name or '}'")
    } else if message.starts_with("expected `:`") {
        Some("Expected ':' after property name")
    } else if message.starts_with("expected `,` or `}`") {
        Some("Expected ',' or '}' after property value")
    } else if message.starts_with("expected `,` or `]`") {
        Some("Expected ',' or ']' after array element")
    } else if message.starts_with("invalid escape") {
        Some("Bad escaped character")
    } else if message.starts_with("control character") {
        Some("Bad control character in string literal")
    } else if message.starts_with("invalid unicode code point") {
        Some("Bad Unicode escape")
    } else if message.starts_with("unterminated string") {
        Some("Unterminated string")
    } else {
        None
    }
}

fn line_column(chars: &[char], position: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut last_break = None;
    for (index, character) in chars.iter().take(position).enumerate() {
        if *character == '\n' {
            line += 1;
            last_break = Some(index);
        }
    }
    match last_break {
        Some(index) => (line, position - index),
        None => (line, position + 1),
    }
}

/// JS 真值：`false` / `0` / `NaN` / `""` / `null` / `undefined` 为假。
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|value| value != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `summarizeHooks` 的响应键（顺序固定）。
fn summarize(layers: &[Layer], scope: &HooksScope, run_mode: &str) -> Vec<(String, Value)> {
    let mut events: Vec<Value> = Vec::new();
    let mut event_index: Vec<(String, usize)> = Vec::new();
    let mut unsupported: Vec<(String, u64)> = Vec::new();
    let mut total_commands = 0u64;
    let mut per_layer: Vec<u64> = vec![0; layers.len()];

    for (layer_pos, layer) in layers.iter().enumerate() {
        let excluded = !scope.allows(layer.name);
        let mut layer_count = 0u64;
        let Some(Value::Object(hooks)) = &layer.hooks else {
            per_layer[layer_pos] = layer_count;
            continue;
        };
        for (event, groups) in unique_entries(hooks) {
            let Value::Array(groups) = groups else {
                continue;
            };
            let supported = CLAUDE_EVENTS.iter().position(|name| name == event);
            if supported.is_none() {
                let count = groups_hook_count(groups);
                layer_count += count;
                add_count(&mut unsupported, event, count);
                continue;
            }
            let entry = match event_index.iter().find(|(name, _)| name == event) {
                Some((_, index)) => *index,
                None => {
                    let mut map = Map::new();
                    map.insert("event".to_owned(), Value::String(event.clone()));
                    map.insert("commands".to_owned(), Value::Array(Vec::new()));
                    events.push(Value::Object(map));
                    event_index.push((event.clone(), events.len() - 1));
                    events.len() - 1
                }
            };
            for group in groups {
                let Some(commands) = group.get("hooks").and_then(Value::as_array) else {
                    continue;
                };
                for command in commands {
                    if command.get("type").and_then(Value::as_str) != Some("command") {
                        continue;
                    }
                    let Some(shell) = command.get("command").filter(|value| is_truthy(value))
                    else {
                        continue;
                    };
                    layer_count += 1;
                    if !excluded {
                        total_commands += 1;
                    }
                    let mut item = Map::new();
                    item.insert("event".to_owned(), Value::String(event.clone()));
                    item.insert(
                        "layer".to_owned(),
                        Value::String(layer.name.as_str().to_owned()),
                    );
                    item.insert("source".to_owned(), Value::String(layer.path.clone()));
                    if let Some(matcher) = group.get("matcher").filter(|value| is_truthy(value)) {
                        item.insert("matcher".to_owned(), matcher.clone());
                    }
                    item.insert("command".to_owned(), shell.clone());
                    item.insert(
                        "timeout".to_owned(),
                        command
                            .get("timeout")
                            .filter(|value| !value.is_null())
                            .cloned()
                            .unwrap_or_else(|| Value::from(DEFAULT_TIMEOUT)),
                    );
                    item.insert("excluded".to_owned(), Value::Bool(excluded));
                    if let Some(Value::Object(map)) = events.get_mut(entry) {
                        if let Some(Value::Array(commands)) = map.get_mut("commands") {
                            commands.push(Value::Object(item));
                        }
                    }
                }
            }
        }
        per_layer[layer_pos] = layer_count;
    }

    events.sort_by_key(|entry| {
        entry
            .get("event")
            .and_then(Value::as_str)
            .and_then(|name| {
                CLAUDE_EVENTS
                    .iter()
                    .position(|candidate| candidate == &name)
            })
            .unwrap_or(usize::MAX)
    });

    let files = layers
        .iter()
        .enumerate()
        .map(|(index, layer)| {
            let mut map = Map::new();
            map.insert(
                "layer".to_owned(),
                Value::String(layer.name.as_str().to_owned()),
            );
            map.insert("path".to_owned(), Value::String(layer.path.clone()));
            map.insert("exists".to_owned(), Value::Bool(layer.exists));
            if let Some(error) = &layer.error {
                map.insert("error".to_owned(), Value::String(error.clone()));
            }
            map.insert(
                "excluded".to_owned(),
                Value::Bool(!scope.allows(layer.name)),
            );
            map.insert("commands".to_owned(), Value::from(per_layer[index]));
            Value::Object(map)
        })
        .collect::<Vec<_>>();

    let unsupported_events = unsupported
        .into_iter()
        .map(|(event, count)| {
            let mut map = Map::new();
            map.insert("event".to_owned(), Value::String(event));
            map.insert("count".to_owned(), Value::from(count));
            Value::Object(map)
        })
        .collect::<Vec<_>>();

    vec![
        ("runMode".to_owned(), Value::String(run_mode.to_owned())),
        ("scope".to_owned(), scope.to_json()),
        ("files".to_owned(), Value::Array(files)),
        ("events".to_owned(), Value::Array(events)),
        ("totalCommands".to_owned(), Value::from(total_commands)),
        (
            "unsupportedEvents".to_owned(),
            Value::Array(unsupported_events),
        ),
    ]
}

/// `Object.entries` 的键语义：重复键保留首次出现的位置、取最后一个值。
fn unique_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut out: Vec<(&String, &Value)> = Vec::with_capacity(map.len());
    for (key, value) in map {
        match out.iter_mut().find(|(name, _)| *name == key) {
            Some(slot) => slot.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

/// `groups.reduce((sum, group) => sum + (group.hooks?.length ?? 0), 0)` 的单组取值。
fn hook_array_len(hooks: Option<&Value>) -> u64 {
    match hooks {
        Some(Value::Array(items)) => items.len() as u64,
        Some(Value::String(text)) => utf16_len(text) as u64,
        _ => 0,
    }
}

fn groups_hook_count(groups: &[Value]) -> u64 {
    groups
        .iter()
        .map(|group| hook_array_len(group.get("hooks")))
        .sum()
}

fn add_count(counts: &mut Vec<(String, u64)>, event: &str, amount: u64) {
    match counts.iter_mut().find(|(name, _)| name == event) {
        Some((_, count)) => *count += amount,
        None => counts.push((event.to_owned(), amount)),
    }
}

/// `path.join(a, b)` 的展示形态：统一成本机分隔符，折叠重复分隔符。
fn join_display(root: &Path, rest: &str) -> String {
    let root = root.to_string_lossy();
    let mut out = String::new();
    let mut previous_separator = false;
    let root_has_text = !root.is_empty();
    let mut push = |character: char, out: &mut String| {
        let character = if character == '/' || character == '\\' {
            std::path::MAIN_SEPARATOR
        } else {
            character
        };
        if character == std::path::MAIN_SEPARATOR {
            if previous_separator {
                return;
            }
            previous_separator = true;
        } else {
            previous_separator = false;
        }
        out.push(character);
    };
    for character in root.chars() {
        push(character, &mut out);
    }
    if root_has_text {
        push(std::path::MAIN_SEPARATOR, &mut out);
    }
    for character in rest.chars() {
        if character == '/' && out.is_empty() {
            continue;
        }
        push(character, &mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// /plugin-ui/<id>/<path>
// ---------------------------------------------------------------------------

const PLUGIN_UI_PREFIX: &str = "/plugin-ui/";

/// `/plugin-ui/*` 的两条模式：`{*rest}` 匹配 `/plugin-ui/<id>/<path>`，`/plugin-ui/` 单独一条
/// 是因为 matchit 的 catch-all 不匹配空余段（Node 对 `/plugin-ui/` 回 400）。
pub fn plugin_ui_router() -> Router<AppState> {
    Router::new()
        .route("/plugin-ui/{*rest}", any(plugin_ui))
        .route("/plugin-ui/", any(plugin_ui))
}

/// 插件面板静态资源（↔ `server.ts:3844-3887`）。
///
/// Node 的这个分支**不判方法**：`POST /plugin-ui/x/a.css` 照样返回文件，只有 OPTIONS 预检
/// 提前回 204。所以按 `any` 注册、方法差异在这里处理。
pub async fn plugin_ui(State(state): State<AppState>, request: Request) -> Response {
    let method = request.method().clone();
    if method == Method::OPTIONS {
        // 预检在 Node 里排在鉴权之前；旁路里中间件先过 token，能到这里的已经带对了凭据
        return cors(
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        );
    }

    // Node 的 `pathname` 来自 `new URL(request.url)`：`\` 当 `/`、`.`/`..` 段先被消解。
    // `/plugin-ui/x/../../y` 因此在 Node 里连这个分支都进不去，只能照它的兜底 404 回话。
    let pathname = normalize_pathname(request.uri().path());
    let Some(rest) = pathname.strip_prefix(PLUGIN_UI_PREFIX) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("not_found", format!("No route for {method} {pathname}")),
        );
    };
    // `const slash = rest.indexOf("/"); if (slash <= 0)`：缺 `/` 或 id 为空都回 400
    let slash = match rest.find('/') {
        Some(0) | None => {
            return plugin_ui_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "expected /plugin-ui/<id>/<path>",
            );
        }
        Some(index) => index,
    };
    let (Some(plugin_id), Some(relative)) = (
        decode_uri_component(&rest[..slash]),
        decode_uri_component(&rest[slash + 1..]),
    ) else {
        // `decodeURIComponent` 抛 URIError（`%zz` 或非 UTF-8 字节），Node 的外层 catch 转成 400
        return plugin_ui_error(StatusCode::BAD_REQUEST, "invalid_request", "URI malformed");
    };

    let workspace = state.inner.workspace.clone();
    let home_dir = state.inner.home_dir.clone();
    let lookup =
        tokio::task::spawn_blocking(move || lookup_ui_dir(&workspace, &home_dir, &plugin_id)).await;
    let ui_dir = match lookup {
        Ok(UiLookup::Found(dir)) => dir,
        Ok(UiLookup::NoUi) => {
            return plugin_ui_error(StatusCode::NOT_FOUND, "not_found", "plugin has no ui");
        }
        Ok(UiLookup::UnknownPlugin) => {
            return plugin_ui_error(StatusCode::NOT_FOUND, "not_found", "plugin not found");
        }
        Err(error) => {
            return plugin_ui_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("plugin lookup failed: {error}"),
            );
        }
    };

    let target = resolve_from(&ui_dir, &relative);
    // Node 是 `target !== uiDir && !target.startsWith(uiDir + path.sep)`
    if target != ui_dir && !is_inside(&ui_dir, &target) {
        return plugin_ui_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "path outside the plugin ui directory",
        );
    }

    let content_type = mime_for_file(&target.to_string_lossy());
    let read = tokio::task::spawn_blocking(move || read_plugin_file(&target)).await;
    let outcome = match read {
        Ok(outcome) => outcome,
        Err(error) => {
            return plugin_ui_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("plugin file read failed: {error}"),
            );
        }
    };
    let bytes = match outcome {
        ReadOutcome::File(bytes) => bytes,
        ReadOutcome::NotAFile => {
            return plugin_ui_error(StatusCode::NOT_FOUND, "not_found", "not a file");
        }
        ReadOutcome::Missing => {
            return plugin_ui_error(StatusCode::NOT_FOUND, "not_found", "file not found");
        }
    };

    let content_length = bytes.len();
    // HEAD 由 Node 的 HTTP 栈去掉响应体但保留 content-length，这里自己置空
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    cors(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, content_length)
            // 开发期改完 HTML 刷新即可生效（Node 逐字如此）
            .header(header::CACHE_CONTROL, "no-store")
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    )
}

/// 插件 id → `<插件目录>/ui`（↔ `server.ts:3853-3866`）。
enum UiLookup {
    Found(PathBuf),
    NoUi,
    UnknownPlugin,
}

/// 用磁盘语义重建 Node 的描述符：`load_plugins_readonly` 与 `discoverPlugins` / `readPluginManifest`
/// / 启用状态逐条对齐（含被遮蔽条目的 `enabled: false` 与 manifest 报错）。
fn lookup_ui_dir(workspace: &Path, home_dir: &Path, plugin_id: &str) -> UiLookup {
    let disabled = disabled_plugins();
    let builtin_dir = builtin_plugins_dir();
    let loaded = load_plugins_readonly(&LoadOptions {
        workspace,
        home_dir,
        builtin_dir: &builtin_dir,
        disabled: &disabled,
    });
    // `descriptors().find(...)`：被遮蔽的条目排在前面，命中时同样没有 ui
    let Some(descriptor) = loaded
        .descriptors
        .iter()
        .find(|descriptor| descriptor.id() == plugin_id)
    else {
        return UiLookup::UnknownPlugin;
    };
    // Node 在 `if (!descriptor.enabled) continue` 之后才探测面板：禁用或 manifest 报错的插件没有 ui
    if !descriptor.enabled() || descriptor.error().is_some() {
        return UiLookup::NoUi;
    }
    let Some(plugin_dir) = descriptor.path().parent() else {
        return UiLookup::NoUi;
    };
    let ui_dir = plugin_dir.join("ui");
    let has_panel = is_file(&ui_dir.join("index.html"));
    // 只有 `ui/client.js`（manifest 的 client 入口）也算面板：Node 的 `descriptor.ui` 是并集
    let has_client = descriptor
        .manifest()
        .and_then(|manifest| manifest.client.as_deref())
        .is_some();
    if has_panel || has_client {
        UiLookup::Found(ui_dir)
    } else {
        UiLookup::NoUi
    }
}

/// Node 的 `builtinPluginsDir()` = `MEOWCODE_BUILTIN_PLUGINS_DIR || <dist>/plugins/builtin`。
/// 旁路进程没有 dist 的基点，只有环境变量覆盖时才发现内置插件（内置插件目前都不带 `ui/`）。
fn builtin_plugins_dir() -> PathBuf {
    env_text("MEOWCODE_BUILTIN_PLUGINS_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default()
}

enum ReadOutcome {
    File(Vec<u8>),
    NotAFile,
    Missing,
}

/// `stat` 后再 `readFile`：前者失败与后者失败在 Node 里都落同一个 catch（"file not found"），
/// 只有「存在但不是文件」单独回 "not a file"。
fn read_plugin_file(target: &Path) -> ReadOutcome {
    match std::fs::metadata(target) {
        Ok(meta) if meta.is_file() => match std::fs::read(target) {
            Ok(bytes) => ReadOutcome::File(bytes),
            Err(_) => ReadOutcome::Missing,
        },
        Ok(_) => ReadOutcome::NotAFile,
        Err(_) => ReadOutcome::Missing,
    }
}

fn plugin_ui_error(status: StatusCode, code: &str, message: &str) -> Response {
    cors(json_response(status, &ErrorBody::new(code, message)))
}

/// `/plugin-ui/*` 的每个响应都带这两枚 CORS 头：dev 下渲染层在 Vite 源、打包后在 `file://`，
/// 取脚本都是跨源请求（↔ `server.ts:1252-1260` 在鉴权之前就写好了头）。
fn cors(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    response
}

/// `new URL(url).pathname` 的路径归一：`\` 当 `/`（http 是 special scheme），并消解 `.` / `..`
/// 段（含 `%2e` 写法）。空段原样保留——`/plugin-ui/x//a.css` 在 Node 里是 403 而不是 404。
fn normalize_pathname(raw: &str) -> String {
    let unified = raw.replace('\\', "/");
    let parts: Vec<&str> = unified.split('/').collect();
    let mut segments: Vec<&str> = Vec::with_capacity(parts.len());
    let mut trailing_slash = false;
    for (index, segment) in parts.iter().copied().enumerate().skip(1) {
        let last = index + 1 == parts.len();
        match dot_kind(segment) {
            DotKind::Single => trailing_slash = last,
            DotKind::Double => {
                segments.pop();
                trailing_slash = last;
            }
            DotKind::None => {
                segments.push(segment);
                trailing_slash = false;
            }
        }
    }
    let mut path = String::from("/");
    path.push_str(&segments.join("/"));
    if trailing_slash && !path.ends_with('/') {
        path.push('/');
    }
    path
}

enum DotKind {
    None,
    Single,
    Double,
}

/// WHATWG 的点段判定：`.`/`%2e` 与 `..`/`.%2e`/`%2e.`/`%2e%2e`（大小写不敏感）。
fn dot_kind(segment: &str) -> DotKind {
    match segment.to_ascii_lowercase().as_str() {
        "." | "%2e" => DotKind::Single,
        ".." | ".%2e" | "%2e." | "%2e%2e" => DotKind::Double,
        _ => DotKind::None,
    }
}

/// `decodeURIComponent`：`+` 不转空格；非法 `%` 序列或解不出 UTF-8 时返回 `None`
/// （Node 抛 URIError，外层 catch 转成 400 `URI malformed`）。
fn decode_uri_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            out.push(high << 4 | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 预览与插件 UI 共用的 MIME 映射：完整照抄 `server.ts:524-555`，未知扩展名落
/// `application/octet-stream`。（`routes_assets.rs` 里有一份同样的私有副本，两处都只服务这一张表。）
fn mime_for_file(file: &str) -> &'static str {
    let extension = extension_of(file);
    match extension
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "woff2" => "font/woff2",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "m4v" => "video/x-m4v",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}
