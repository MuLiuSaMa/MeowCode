//! `/config/*` 开关族（Node `src/server/server.ts:4706-5092` + `:5072-5092`）。
//!
//! 逐条来源：
//!
//! | 路由 | Node |
//! | --- | --- |
//! | `GET/PUT /config/memory` + 别名 `/config/memory-extraction` | `:4706-4731` |
//! | `GET/PUT /config/learning` | `:4733-4752` |
//! | `GET/PUT /config/provider-fallback` | `:4753-4772` |
//! | `GET/PUT /config/aux-model` | `:4773-4796` |
//! | `PUT /config/agent-limits` | `:4798-4809` |
//! | `PUT /config/web-options` | `:4810-4832` |
//! | `PUT /config/bot-contributor` | `:4833-4839` |
//! | `GET/PUT /config/proxy` | `:4840-4905` |
//! | `GET/PUT /config/instructions` | `:4906-4946` |
//! | `GET/PUT /config/speech-style` | `:4947-4974` |
//! | `GET/PUT /config/sandbox` | `:4975-5070` |
//! | `POST /config/sandbox/probe` | `:5072-5080` |
//! | `POST /config/sandbox/revoke` | `:5081-5092` |
//!
//! 响应字节由 [`JsObject`] 逐键写死（键序 = Node 对象字面量的展开顺序）。错误体复用
//! [`ErrorBody`] 的 `{error:{code,message}}`，与 `sendError` 同形。
//!
//! # 运行态
//!
//! Node 的这些值都是 server 进程里的模块级 `let`，PUT 后广播到前台/侧边/后台 runtime。
//! Rust 旁路没有常驻 runtime，统一落在 [`RuntimeSettings`]（app 持有一份 `shared()`）；
//! 回合层直接读同一份即可看到热切换后的值。`/config/sandbox` 还会把结果镜像进
//! `meow-sandbox` 的进程级单例，工具执行层无需改读取路径。
//!
//! # 未接线
//!
//! Node 的 PUT 还会调用 `runtime.setInstructionSettings()` / `setAuxProvider()` 等，
//! 并广播给所有存活 runtime；Rust 侧这些读取方要改为读 [`RuntimeSettings`]（见 handoff）。

use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post, put};
use serde_json::{Map, Value};

use meow_protocol::ErrorBody;
use meow_sandbox::{
    ExecSpec, RunnerInvocation, SandboxConfigErrorCode, SandboxMode, SandboxSettings,
    build_runner_argv, default_sandbox_temp_root, normalize_sandbox_settings,
    resolve_executable_on_path, runner_env, sandbox_error_message,
};
use meow_session::json::{JsObject, JsValue};

use crate::runtime_settings::{
    InstructionSettings, ProxyConfig, ProxyMode, RuntimeSettings, SpeechStyle, WebConfig,
    node_platform, normalize_subagent_limits, normalize_web_config,
};
use crate::{AppState, json_response, json_text};

// ---------------------------------------------------------------------------
// 响应
// ---------------------------------------------------------------------------

fn json_object(status: StatusCode, object: JsObject) -> Response {
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(status, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize",
        ),
    }
}

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn enabled_body(enabled: bool) -> Response {
    let mut object = JsObject::new();
    object.set("enabled", JsValue::Bool(enabled));
    json_object(StatusCode::OK, object)
}

/// `readJsonBody`：空 body 当 `{}`。
///
/// 与 Node 的已知差异：`JSON.parse` 失败时 Node 把 V8 的 SyntaxError 文案原样放进
/// `invalid_request`；这里用 serde_json 的文案（状态码/错误码一致，message 不同）。
fn parse_body(body: &Bytes) -> Result<Value, Response> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(body).map_err(|error| invalid_request(error.to_string()))
}

fn workspace_of(state: &AppState) -> String {
    state.inner.workspace.to_string_lossy().to_string()
}

// ---------------------------------------------------------------------------
// 路由表
// ---------------------------------------------------------------------------

/// 默认装配：运行态取进程级单例（Node 模块级 `let` 的等价物）。
///
/// 与需求里 `router(state: AppState)` 的签名差异：axum 的 `Router<AppState>` 表示
/// 「尚未 with_state」，无法在同一个返回值里消费 state。state 仍由外层 `.with_state()` 提供；
/// [`router_with_settings`] 额外把同一份 state 挂成 Extension，供只挂本模块的测试/旁路使用。
pub fn router(state: AppState) -> Router<AppState> {
    router_with_settings(state, RuntimeSettings::shared())
}

/// 测试与显式装配：由调用方决定运行态实例，避免并行用例共享进程单例。
pub fn router_with_settings(state: AppState, settings: Arc<RuntimeSettings>) -> Router<AppState> {
    Router::new()
        .route("/config/memory", get(get_memory).put(put_memory))
        .route("/config/memory-extraction", get(get_memory).put(put_memory))
        .route("/config/learning", get(get_learning).put(put_learning))
        .route(
            "/config/provider-fallback",
            get(get_provider_fallback).put(put_provider_fallback),
        )
        .route("/config/aux-model", get(get_aux_model).put(put_aux_model))
        .route(
            "/config/island-model",
            get(get_island_model).put(put_island_model),
        )
        .route("/config/agent-limits", put(put_agent_limits))
        .route("/config/web-options", put(put_web_options))
        .route("/config/bot-contributor", put(put_bot_contributor))
        .route("/config/proxy", get(get_proxy).put(put_proxy))
        .route(
            "/config/instructions",
            get(get_instructions).put(put_instructions),
        )
        .route(
            "/config/speech-style",
            get(get_speech_style).put(put_speech_style),
        )
        .route("/config/sandbox", get(get_sandbox).put(put_sandbox))
        .route("/config/sandbox/probe", post(probe_sandbox_route))
        .route("/config/sandbox/revoke", post(revoke_sandbox_route))
        // Extension 不改变 Router 的 state 泛型，只给本模块的 handler 提供实例。
        .layer(Extension(state))
        .layer(Extension(settings))
}

// ---------------------------------------------------------------------------
// 布尔开关：memory / learning / provider-fallback
// ---------------------------------------------------------------------------

async fn get_memory(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    enabled_body(settings.memory_enabled())
}

async fn put_memory(Extension(settings): Extension<Arc<RuntimeSettings>>, body: Bytes) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return invalid_request("enabled must be a boolean");
    };
    settings.set_memory_enabled(enabled);
    enabled_body(settings.memory_enabled())
}

async fn get_learning(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    enabled_body(settings.learning_enabled())
}

async fn put_learning(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return invalid_request("enabled must be a boolean");
    };
    settings.set_learning_enabled(enabled);
    enabled_body(settings.learning_enabled())
}

async fn get_provider_fallback(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    enabled_body(settings.provider_fallback_enabled())
}

async fn put_provider_fallback(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return invalid_request("enabled must be a boolean");
    };
    settings.set_provider_fallback_enabled(enabled);
    enabled_body(settings.provider_fallback_enabled())
}

// ---------------------------------------------------------------------------
// 辅助任务模型
// ---------------------------------------------------------------------------

fn aux_body(value: Option<&str>) -> Response {
    let mut object = JsObject::new();
    object.set(
        "providerId",
        match value {
            Some(value) => JsValue::from(value),
            None => JsValue::Null,
        },
    );
    json_object(StatusCode::OK, object)
}

async fn get_aux_model(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    aux_body(settings.aux_provider().as_deref())
}

async fn put_aux_model(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    // `providerId !== null && typeof !== "string"`：缺键（undefined）也回 400。
    match body.get("providerId") {
        Some(Value::Null) => {}
        Some(Value::String(_)) => {}
        _ => return invalid_request("providerId must be a string or null"),
    }
    let value = match body.get("providerId") {
        Some(Value::String(raw)) => {
            let trimmed = meow_sandbox::jsstr::js_trim(raw);
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        _ => None,
    };
    settings.set_aux_provider(value);
    aux_body(settings.aux_provider().as_deref())
}

// ---------------------------------------------------------------------------
// 悬浮岛模型
// ---------------------------------------------------------------------------

async fn get_island_model(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    aux_body(settings.island_provider().as_deref())
}

async fn put_island_model(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    match body.get("providerId") {
        Some(Value::Null) | Some(Value::String(_)) => {}
        _ => return invalid_request("providerId must be a string or null"),
    }
    let value = match body.get("providerId") {
        Some(Value::String(raw)) => {
            let trimmed = meow_sandbox::jsstr::js_trim(raw);
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        _ => None,
    };
    settings.set_island_provider(value);
    aux_body(settings.island_provider().as_deref())
}

// ---------------------------------------------------------------------------
// 并行子 Agent 上限
// ---------------------------------------------------------------------------

async fn put_agent_limits(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let limits = normalize_subagent_limits(body.get("limits"));
    settings.set_subagent_limits(limits.clone());
    let mut object = JsObject::new();
    let mut payload = JsObject::new();
    for (id, value) in limits {
        payload.set(id, JsValue::from(i64::from(value)));
    }
    object.set("limits", JsValue::Object(payload));
    json_object(StatusCode::OK, object)
}

// ---------------------------------------------------------------------------
// 网页搜索与获取
// ---------------------------------------------------------------------------

fn web_body(config: &WebConfig) -> Response {
    let mut object = JsObject::new();
    object.set(
        "searchProvider",
        JsValue::from(config.search_provider.as_str()),
    );
    object.set(
        "fetchProvider",
        JsValue::from(config.fetch_provider.as_str()),
    );
    object.set(
        "sendOriginalQuestion",
        JsValue::Bool(config.send_original_question),
    );
    object.set(
        "hasDeepseekApiKey",
        JsValue::Bool(!config.deepseek_api_key.is_empty()),
    );
    json_object(StatusCode::OK, object)
}

async fn put_web_options(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let next = normalize_web_config(&settings.web_options(), Some(&body));
    settings.set_web_options(next.clone());
    web_body(&next)
}

// ---------------------------------------------------------------------------
// 机器人贡献者
// ---------------------------------------------------------------------------

async fn put_bot_contributor(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let requested = matches!(body.get("enabled"), Some(Value::Bool(true)));
    let enabled = settings.set_bot_contributor(requested);
    // 热切换：下一次 shell / job 执行就该用新的 hooksPath（Node 的模块级 `enabled` 同义）
    crate::settings_bridge::apply_bot_hooks(&settings);
    enabled_body(enabled)
}

// ---------------------------------------------------------------------------
// 网络代理
// ---------------------------------------------------------------------------

fn proxy_body(config: &ProxyConfig) -> Response {
    let mut object = JsObject::new();
    object.set("mode", JsValue::from(config.mode.as_str()));
    object.set("url", JsValue::from(config.url.as_str()));
    json_object(StatusCode::OK, object)
}

async fn get_proxy(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    proxy_body(&settings.proxy())
}

async fn put_proxy(Extension(settings): Extension<Arc<RuntimeSettings>>, body: Bytes) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(mode) = body
        .get("mode")
        .and_then(Value::as_str)
        .and_then(ProxyMode::parse)
    else {
        return invalid_request("mode must be direct|system|manual");
    };
    let url = match body.get("url") {
        Some(Value::String(raw)) => meow_sandbox::jsstr::js_trim(raw).to_owned(),
        _ => String::new(),
    };
    settings.set_proxy(ProxyConfig { mode, url });
    proxy_body(&settings.proxy())
}

// ---------------------------------------------------------------------------
// AGENTS.md / CLAUDE.md 导入
// ---------------------------------------------------------------------------

fn instructions_body(settings: InstructionSettings) -> Response {
    let mut object = JsObject::new();
    object.set("includeAgentsMd", JsValue::Bool(settings.include_agents_md));
    object.set("includeClaudeMd", JsValue::Bool(settings.include_claude_md));
    json_object(StatusCode::OK, object)
}

async fn get_instructions(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    instructions_body(settings.instructions_settings())
}

async fn put_instructions(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let agents = body.get("includeAgentsMd").and_then(Value::as_bool);
    let claude = body.get("includeClaudeMd").and_then(Value::as_bool);
    if agents.is_none() && claude.is_none() {
        return invalid_request("includeAgentsMd or includeClaudeMd must be a boolean");
    }
    let mut next = settings.instructions_settings();
    if let Some(value) = agents {
        next.include_agents_md = value;
    }
    if let Some(value) = claude {
        next.include_claude_md = value;
    }
    settings.set_instructions_settings(next);
    instructions_body(settings.instructions_settings())
}

// ---------------------------------------------------------------------------
// 语色
// ---------------------------------------------------------------------------

fn speech_body(style: SpeechStyle) -> Response {
    let mut object = JsObject::new();
    object.set("style", JsValue::from(style.as_str()));
    json_object(StatusCode::OK, object)
}

async fn get_speech_style(Extension(settings): Extension<Arc<RuntimeSettings>>) -> Response {
    speech_body(settings.speech_style())
}

async fn put_speech_style(
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(style) = body
        .get("style")
        .and_then(Value::as_str)
        .and_then(SpeechStyle::parse)
    else {
        return invalid_request(r#"style must be "normal", "tafei" or "dazui""#);
    };
    settings.set_speech_style(style);
    speech_body(settings.speech_style())
}

// ---------------------------------------------------------------------------
// 命令沙箱
// ---------------------------------------------------------------------------

fn sandbox_object(settings: &SandboxSettings) -> JsObject {
    let mut object = JsObject::new();
    object.set("enabled", JsValue::Bool(settings.enabled));
    object.set(
        "mode",
        JsValue::from(match settings.mode {
            SandboxMode::Off => "off",
            SandboxMode::WorkspaceWrite => "workspace-write",
            SandboxMode::ReadOnly => "read-only",
        }),
    );
    object.set(
        "writableRoots",
        JsValue::Array(
            settings
                .writable_roots
                .iter()
                .map(|root| JsValue::from(root.as_str()))
                .collect(),
        ),
    );
    object.set("allowTemp", JsValue::Bool(settings.allow_temp));
    object.set("grantTimeoutMs", JsValue::from(settings.grant_timeout_ms));
    object.set("confirmDelete", JsValue::Bool(settings.confirm_delete));
    object
}

fn sandbox_body(settings: &SandboxSettings, workspace: &str, probe_ms: Option<i64>) -> Response {
    let mut object = sandbox_object(settings);
    let platform = node_platform();
    object.set("platform", JsValue::from(platform));
    object.set("supported", JsValue::Bool(platform == "win32"));
    object.set("workspace", JsValue::from(workspace));
    if let Some(duration) = probe_ms {
        object.set("probeDurationMs", JsValue::from(duration));
    }
    json_object(StatusCode::OK, object)
}

async fn get_sandbox(
    State(state): State<AppState>,
    Extension(settings): Extension<Arc<RuntimeSettings>>,
) -> Response {
    sandbox_body(&settings.sandbox(), &workspace_of(&state), None)
}

fn is_existing_directory(path: &str) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

/// `path.isAbsolute` 的平台语义。Windows 上 Node 的 `win32.isAbsolute` 还认
/// `C:foo`（盘符 + 冒号）与 `\foo` / `/foo`（只带根分隔符），比 Rust 的
/// `Path::is_absolute`（要求 prefix + root）宽；这里逐字节照抄 Node 的判定。
fn is_absolute_like_node(path: &str) -> bool {
    if node_platform() != "win32" {
        return path.starts_with('/');
    }
    let bytes = path.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if first == 0x5C || first == b'/' {
        return true;
    }
    bytes.len() > 2 && first.is_ascii_alphabetic() && bytes[1] == b':'
}

async fn put_sandbox(
    State(state): State<AppState>,
    Extension(settings): Extension<Arc<RuntimeSettings>>,
    body: Bytes,
) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Some(value) = body.get("enabled") {
        if !value.is_boolean() {
            return invalid_request("enabled must be a boolean");
        }
    }
    if let Some(value) = body.get("confirmDelete") {
        if !value.is_boolean() {
            return invalid_request("confirmDelete must be a boolean");
        }
    }

    let current = settings.sandbox();
    let enabled = match body.get("enabled") {
        Some(Value::Bool(value)) => *value,
        _ => current.enabled,
    };
    let writable_roots = match body.get("writableRoots") {
        Some(Value::Array(items)) => {
            let roots: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect();
            // Node 检查的是**原始**字符串：带前导空格的绝对路径也会在这里 400。
            for root in &roots {
                if !is_absolute_like_node(root) || !is_existing_directory(root) {
                    return invalid_request(format!(
                        "writable root is not an existing directory: {root}"
                    ));
                }
            }
            roots
        }
        _ => current.writable_roots.clone(),
    };
    let allow_temp = match body.get("allowTemp") {
        Some(Value::Bool(value)) => *value,
        _ => current.allow_temp,
    };
    // 保留原始 double：`normalizeSandboxSettings` 用 `Math.round`（half-up）再夹到
    // 10_000..=600_000，先转 i64 会把 12345.6 变成 12345，少一次进位。
    let grant_timeout_ms = match body.get("grantTimeoutMs") {
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .unwrap_or(current.grant_timeout_ms as f64),
        _ => current.grant_timeout_ms as f64,
    };
    let confirm_delete = match body.get("confirmDelete") {
        Some(Value::Bool(value)) => *value,
        _ => current.confirm_delete,
    };

    let mut merged = Map::new();
    merged.insert("enabled".to_owned(), Value::Bool(enabled));
    merged.insert(
        "mode".to_owned(),
        Value::String("workspace-write".to_owned()),
    );
    merged.insert(
        "writableRoots".to_owned(),
        Value::Array(
            writable_roots
                .iter()
                .map(|root| Value::String(root.clone()))
                .collect(),
        ),
    );
    merged.insert("allowTemp".to_owned(), Value::Bool(allow_temp));
    merged.insert(
        "grantTimeoutMs".to_owned(),
        serde_json::Number::from_f64(grant_timeout_ms)
            .map(Value::Number)
            .unwrap_or(Value::from(current.grant_timeout_ms)),
    );
    merged.insert("confirmDelete".to_owned(), Value::Bool(confirm_delete));
    let next = normalize_sandbox_settings(Some(&Value::Object(merged)), node_platform());

    if enabled && node_platform() != "win32" {
        return error(
            StatusCode::BAD_REQUEST,
            "sandbox_unavailable",
            "The command sandbox is only available on Windows.",
        );
    }

    let workspace = workspace_of(&state);
    let roots_changed = next.writable_roots != current.writable_roots;
    let mut probe_duration_ms = None;
    if next.enabled && (!current.enabled || roots_changed) {
        if workspace.is_empty() {
            return invalid_request("workspace is required");
        }
        let probe = run_probe(&workspace, &next).await;
        if !probe.ok {
            return error(
                StatusCode::BAD_REQUEST,
                "sandbox_unavailable",
                probe
                    .detail
                    .unwrap_or_else(|| "sandbox probe failed".to_owned()),
            );
        }
        probe_duration_ms = Some(probe.duration_ms);
    }

    settings.set_sandbox(next.clone());
    sandbox_body(&next, &workspace, probe_duration_ms)
}

// ---------------------------------------------------------------------------
// 沙箱探针（`probeSandbox` / `revokeSandboxGrantsRemote`）
// ---------------------------------------------------------------------------

struct ProbeResult {
    ok: bool,
    detail: Option<String>,
    duration_ms: i64,
    /// 仅 revoke 使用。
    revoked: bool,
}

fn process_env() -> Map<String, Value> {
    std::env::vars()
        .map(|(key, value)| (key, Value::String(value)))
        .collect()
}

fn current_exe() -> String {
    std::env::current_exe()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// runner 程序：优先 Node runner（`MEOWCODE_SANDBOX_RUNNER` 指定），其次与当前可执行文件
/// 同目录的 Rust 原生 runner，最后回落 dist 里的 Node runner。
///
/// 返回值第三项是 runner 路径（空 = 原生 runner 不需要路径），用于 `runner_missing` 文案。
fn runner_program(env: &Map<String, Value>) -> (String, Vec<String>, String) {
    let node = env
        .get("MEOWCODE_SANDBOX_NODE")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(current_exe);

    if let Some(runner) = env
        .get("MEOWCODE_SANDBOX_RUNNER")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return (node, vec![runner.to_owned()], runner.to_owned());
    }

    // Rust 侧的原生 runner（`meow-sandbox` 的 bin）：与 server 可执行文件同目录发布。
    let exe = current_exe();
    let exe_dir = std::path::Path::new(&exe)
        .parent()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default();
    let native = if cfg!(windows) {
        format!("{exe_dir}\\meow-sandbox-runner.exe")
    } else {
        format!("{exe_dir}/meow-sandbox-runner")
    };
    if !exe_dir.is_empty() && std::path::Path::new(&native).exists() {
        return (native, Vec::new(), String::new());
    }

    // Node 的默认：`new URL("./windows/runner.js", import.meta.url)`。Rust 发行物与
    // 桌面端的 dist 同级，因此按 cwd 下的 dist 目录回落。
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default();
    let runner = if cfg!(windows) {
        format!("{cwd}\\dist\\agent\\sandbox\\windows\\runner.js")
    } else {
        format!("{cwd}/dist/agent/sandbox/windows/runner.js")
    };
    (node, vec![runner.clone()], runner)
}

fn runner_spec(
    workspace: &str,
    settings: &SandboxSettings,
    invocation: RunnerInvocation,
) -> Result<ExecSpec, ProbeResult> {
    let env = process_env();
    let (file, mut args, runner_path) = runner_program(&env);
    if !runner_path.is_empty() && !std::path::Path::new(&runner_path).exists() {
        return Err(ProbeResult {
            ok: false,
            detail: Some(format!(
                "{}: {}",
                sandbox_error_message(SandboxConfigErrorCode::RunnerMissing),
                runner_path
            )),
            duration_ms: 0,
            revoked: false,
        });
    }
    args.extend(build_runner_argv(&invocation));
    Ok(ExecSpec {
        file,
        args,
        cwd: workspace.to_owned(),
        env: runner_env(&meow_tool_exec::command_env(&env), &env),
        timeout_ms: settings.grant_timeout_ms,
        max_capture_bytes: meow_sandbox::exec::RUNNER_CAPTURE_MAX_BYTES,
        close_stdin: true,
        windows_hide: Some(true),
    })
}

async fn run_runner(
    workspace: &str,
    settings: &SandboxSettings,
    invocation: RunnerInvocation,
) -> ProbeResult {
    let started = Instant::now();
    let spec = match runner_spec(workspace, settings, invocation) {
        Ok(spec) => spec,
        // Node 在 runner 缺失时直接返回 `durationMs: 0`，不把探测前的开销算进去。
        Err(failure) => return failure,
    };
    let executed =
        tokio::task::spawn_blocking(move || meow_tool_exec::run_capture(&spec, None, None)).await;
    let duration_ms = started.elapsed().as_millis() as i64;
    let Ok(outcome) = executed else {
        return ProbeResult {
            ok: false,
            detail: Some("sandbox probe failed".to_owned()),
            duration_ms,
            revoked: false,
        };
    };
    let exec = outcome.exec;
    if exec.code == Some(0) && !exec.timed_out && exec.spawn_error.is_none() {
        let revoked = String::from_utf8_lossy(&exec.stdout).trim() == "revoked";
        return ProbeResult {
            ok: true,
            detail: None,
            duration_ms,
            revoked,
        };
    }
    ProbeResult {
        ok: false,
        detail: Some(meow_sandbox::exec::failure_detail(
            exec.code,
            exec.timed_out,
            exec.spawn_error.as_deref(),
            &exec.stdout,
            &exec.stderr,
        )),
        duration_ms,
        revoked: false,
    }
}

async fn run_probe(workspace: &str, settings: &SandboxSettings) -> ProbeResult {
    if node_platform() != "win32" {
        return ProbeResult {
            ok: false,
            detail: Some(sandbox_error_message(SandboxConfigErrorCode::NotWin32).to_owned()),
            duration_ms: 0,
            revoked: false,
        };
    }
    let env = process_env();
    // Node 先判 runner 是否存在，再解析 cmd.exe；顺序反了会把 runner_missing 误报成
    // cannot resolve cmd.exe。
    let (_, _, runner_path) = runner_program(&env);
    if !runner_path.is_empty() && !std::path::Path::new(&runner_path).exists() {
        return ProbeResult {
            ok: false,
            detail: Some(format!(
                "{}: {}",
                sandbox_error_message(SandboxConfigErrorCode::RunnerMissing),
                runner_path
            )),
            duration_ms: 0,
            revoked: false,
        };
    }
    let comspec = env
        .get("ComSpec")
        .and_then(Value::as_str)
        .unwrap_or("cmd.exe");
    let Some(executable) = resolve_executable_on_path(comspec, &env, node_platform())
        .or_else(|| resolve_executable_on_path("cmd.exe", &env, node_platform()))
    else {
        return ProbeResult {
            ok: false,
            detail: Some("cannot resolve cmd.exe".to_owned()),
            duration_ms: 0,
            revoked: false,
        };
    };
    let invocation = RunnerInvocation::Run {
        workspace: workspace.to_owned(),
        writable_roots: settings.writable_roots.clone(),
        temp_root: settings.allow_temp.then(|| default_sandbox_temp_root(&env)),
        mode: SandboxMode::WorkspaceWrite,
        executable,
        args: vec![
            "/d".to_owned(),
            "/s".to_owned(),
            "/c".to_owned(),
            "exit 0".to_owned(),
        ],
    };
    let result = run_runner(workspace, settings, invocation).await;
    if result.ok {
        // `probeSandbox` 成功分支会顺手清理 24h 前的私有 temp（正常路径 runner 自己删）。
        let root = default_sandbox_temp_root(&env);
        if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            meow_sandbox::cleanup_old_sandbox_temp_dirs(&root, elapsed.as_millis() as i64);
        }
    }
    result
}

async fn revoke_remote(workspace: &str, settings: &SandboxSettings) -> ProbeResult {
    if node_platform() != "win32" {
        return ProbeResult {
            ok: false,
            detail: Some(sandbox_error_message(SandboxConfigErrorCode::NotWin32).to_owned()),
            duration_ms: 0,
            revoked: false,
        };
    }
    let invocation = RunnerInvocation::Revoke {
        workspace: workspace.to_owned(),
        writable_roots: settings.writable_roots.clone(),
    };
    run_runner(workspace, settings, invocation).await
}

fn probe_object(result: &ProbeResult) -> JsObject {
    let mut object = JsObject::new();
    object.set("ok", JsValue::Bool(result.ok));
    if let Some(detail) = &result.detail {
        object.set("detail", JsValue::from(detail.as_str()));
    }
    object.set("durationMs", JsValue::from(result.duration_ms));
    object
}

async fn probe_sandbox_route(
    State(state): State<AppState>,
    Extension(settings): Extension<Arc<RuntimeSettings>>,
) -> Response {
    let workspace = workspace_of(&state);
    if workspace.is_empty() {
        return invalid_request("workspace is required");
    }
    let result = run_probe(&workspace, &settings.sandbox()).await;
    let mut object = probe_object(&result);
    object.set("backend", JsValue::from("windows-acl"));
    object.set("workspace", JsValue::from(workspace));
    json_object(StatusCode::OK, object)
}

async fn revoke_sandbox_route(
    State(state): State<AppState>,
    Extension(settings): Extension<Arc<RuntimeSettings>>,
) -> Response {
    let workspace = workspace_of(&state);
    if workspace.is_empty() {
        return invalid_request("workspace is required");
    }
    let result = revoke_remote(&workspace, &settings.sandbox()).await;
    let mut object = JsObject::new();
    object.set("ok", JsValue::Bool(result.ok));
    object.set("revoked", JsValue::Bool(result.revoked));
    if let Some(detail) = &result.detail {
        object.set("detail", JsValue::from(detail.as_str()));
    }
    object.set("durationMs", JsValue::from(result.duration_ms));
    json_object(StatusCode::OK, object)
}
