//! 会话设置族：审批模式 / 会话模式 / 主 Agent 档位 / 架构图 / 模型。
//!
//! 六条路由逐条对齐 `src/server/server.ts`：
//!
//! | 路由 | Node |
//! | --- | --- |
//! | `PUT /session/permissions` | `:3456` |
//! | `GET /session/permissions` | `:3472` |
//! | `PUT /session/mode` | `:3670` |
//! | `PUT /session/agent-profile` | `:3687` |
//! | `PUT /session/architecture` | `:3704` |
//! | `PUT /session/model` | `:5123` |
//!
//! # 落盘形态
//!
//! Node 的这些路由最后都走 `session.appendSessionSettings(settings)`：一条
//! `{"type":"session_settings","id":…,"parentId":…,"timestamp":…,...settings}` 追加到会话
//! JSONL。键序由调用点的对象字面量决定，逐字节对齐：
//!
//! - 审批模式：`approvalMode, providerId, model`（`runtime.ts:2826-2830`）；
//! - 会话模式：`mode`（`:2849`）；
//! - 档位：`agentProfile, harnessArchitecture`（`:2871`，架构键固定写空串）；
//! - 架构图：`harnessArchitecture`（`:2893`，取消时写空串）；
//! - 模型：`approvalMode, providerId, model[, reasoningEffort]`
//!   （`persistSessionSettings`，`:2748-2760`）。
//!
//! 会话模式还会多写一条：`ensureModeContext` 在可见历史里找不到当前模式的注记时追加
//! `context_note`（`source: "plan"`），正文是
//! `Runtime context: [mode] <mode> (supersedes earlier mode notes):\n<模式指令>`
//! （`runtime.ts:10030-10041`）。压缩点之后的可见历史里已有同前缀 user 消息时不追加；
//! 压缩摘要的保留段按 `keepRecentMessages` 重新计入（与 `effectiveMessages` 同口径）。
//!
//! # 只写盘（旁路阶段的边界）
//!
//! Node 的这些路由同时改 `AgentRuntime` 的内存态，下一回合立即生效：审批模式、会话模式、
//! 档位、`harnessArchitecture`、当前 provider 与模型。Rust 旁路没有常驻 runtime，本模块
//! **只写盘**：运行中的模式切换（`turnApprovalMode` / `turnChatMode`）、
//! `refreshHarness()`、`rebuildToolCatalog()`、`notifyModelSwitch()` 插件 hook 都没有等价物。
//!
//! `PUT /session/model` 也不改服务商配置本身——那本来就在桌面端落盘，Node 只改内存副本。
//! 本模块写入 `providerId/model` 时取 `MEOWCODE_PROVIDERS`（含 magpie 覆盖层）的启动值；
//! 运行中 `PUT /config/providers` 的变更 Rust 看不到。运行时切换待主路迁移完成。
//!
//! 因此**不要**在旁路阶段把这几条路由加进 `desktop/rust-sidecar.cjs` 的 `SIDECAR_ROUTES`：
//! 界面会拿到 200，但还在跑回合的 Node 内存态不跟随。
//!
//! # 读回
//!
//! `GET /session/permissions` 与会话无关的内存态在 Node 里来自 `recoverSession`：最后一条带
//! 该键的 `session_settings`，未知值回落 `auto`（`session-recovery.ts:220`）。Rust 按同一
//! 口径读 `state.json` 指向的会话；没有会话时就是 Node 新 runtime 的默认值 `auto`。

use std::path::PathBuf;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, put};
use serde_json::{Map, Value};

use meow_events::{
    AgentProfileEvent, AgentProfileId as EventAgentProfileId, EventPayload, MeowEvent,
    SessionMode as EventSessionMode, SessionModeEvent,
};
use meow_protocol::ErrorBody;
use meow_session::SessionStore;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_store::harness::{is_architecture_id, is_builtin_id};

use crate::{AppState, json_text};

/// `MODE_NOTE_PREFIX`：模式注记的前缀，`ensureModeContext` 用它判断是否已挂过。
const MODE_NOTE_PREFIX: &str = "Runtime context: [mode]";

/// `PLAN_MODE_PROMPT`（`runtime.ts:343-350`），逐字相同。
const PLAN_MODE_PROMPT: &str = concat!(
    "Plan mode is active for this session.\n",
    "Research first with read-only tools (list_dir, read_file, glob, grep, browser reads). Do not run commands.\n",
    "Stop researching once the plan is executable: reading eighty files for a three-file change wastes the user's turn. If one decision would change the plan and the code cannot settle it, ask the user once.\n",
    "Then write the implementation plan as a markdown document under the workspace plans/ directory (for example plans/2026-10-17-short-slug.md). Cover: goal, current state, step-by-step changes with concrete file paths, risks, and how to verify.\n",
    "Plan mode only allows writing files under plans/: any other write, every command, and every subagent call is rejected. Keep writes focused on the plan document itself.\n",
    "If a checklist already exists, keep its steps current; if there is none, do not create one — the plan document is the deliverable.\n",
    "After the plan document is written, stop and tell the user where it is. The app shows a confirmation panel; implementation starts only after the user confirms. Do not implement anything in this mode.",
);

/// `GOAL_MODE_PROMPT`（`runtime.ts:352-357`），逐字相同。
const GOAL_MODE_PROMPT: &str = concat!(
    "Goal mode is active for this session. Keep working autonomously toward the user's goal across multiple steps until it is fully done.\n",
    "Start by calling admit to declare the task shape (T0 trivial / T1 single lane / T2 parallel lanes); mutating tools stay gated until then. Record the steps with update_plan and keep that plan current.\n",
    "Work lane by lane: implement (yourself or via an implementer subagent), then close every gate in the order your architecture graph defines, dispatching exactly the role each gate names (G4 implement → G5 review → G6 verification, plus the extra gates your graph adds). Never weaken a failing test — a regression is a signal.\n",
    "Stop only when every lane has passed G6 (the run completes itself), or you are blocked on a decision that truly needs the user. When stopping, state what is done, what remains, and what you need.",
);

// ---------------------------------------------------------------------------
// 响应 / 错误
// ---------------------------------------------------------------------------

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    crate::json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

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

fn mode_response(mode: &str) -> Response {
    let mut object = JsObject::new();
    object.set("mode", JsValue::from(mode));
    json_object(StatusCode::OK, object)
}

fn success_response() -> Response {
    let mut object = JsObject::new();
    object.set("success", JsValue::Bool(true));
    json_object(StatusCode::OK, object)
}

// ---------------------------------------------------------------------------
// 请求体（`readJsonBody`）
// ---------------------------------------------------------------------------

/// `readJsonBody`：空 body 当 `{}`。
fn parse_body(body: &Bytes) -> Result<Value, Response> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(body).map_err(|_| invalid_request("Invalid JSON body."))
}

/// `readJsonBody` 之后第一次读属性。`JSON.parse("null")` 在 Node 里是
/// `Cannot read properties of null (reading 'mode')`（顶层 TypeError 被分派链兜成 400）。
fn object_body(body: &Bytes, property: &str) -> Result<Value, Response> {
    let value = parse_body(body)?;
    if value.is_null() {
        return Err(invalid_request(format!(
            "Cannot read properties of null (reading '{property}')"
        )));
    }
    Ok(value)
}

/// `String(value)`：只覆盖错误文案里真的会出现的几种；`undefined` 由调用方补。
fn js_value_text(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => meow_learning::number_text(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_value_text(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn js_text(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(value) => js_value_text(value),
    }
}

/// JS 真值：`undefined` / `null` / `false` / `0` / `NaN` / `""` 为假。
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number
            .as_f64()
            .is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `JSON.parse(JSON.stringify(value))` 到会话 JSON 的 `JsValue`：数字写法与键序由
/// `meow-session` 的 JS 复刻保证（provider 配置里的 model / reasoningEffort 原样落盘）。
fn to_js(value: &Value) -> JsValue {
    JsValue::parse(&value.to_string()).unwrap_or(JsValue::Undefined)
}

// ---------------------------------------------------------------------------
// 当前会话 / 会话设置读取
// ---------------------------------------------------------------------------

fn current_session_path(state: &AppState) -> Option<PathBuf> {
    meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
}

/// 读 `state.json` 的当前会话；文件缺失 / 损坏都当没有会话。
fn load_current(state: &AppState) -> Option<SessionStore> {
    let path = current_session_path(state)?;
    SessionStore::load(&path).ok()
}

fn entry_type(entry: &JsValue) -> Option<String> {
    entry
        .get("type")
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// `session.sessionSettings.<key>`：最后一条**带这个键**的 `session_settings` 条目里的值。
///
/// Node 的 `sessionSettings` getter 只看「键存在」（`!== undefined`），null 也算一次赋值；
/// 非字符串值由各自的 normalizer 回落默认值。
fn last_setting_value<'a>(store: &'a SessionStore, key: &str) -> Option<&'a JsValue> {
    store.entries().iter().rev().find_map(|entry| {
        if entry_type(entry).as_deref() != Some("session_settings") {
            return None;
        }
        entry.get(key)
    })
}

fn last_setting(store: &SessionStore, key: &str) -> Option<String> {
    last_setting_value(store, key)
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// `normalizeApprovalMode`：`default` 是旧客户端的 `ask`，未知值回落 `auto`。
fn normalize_approval_mode(value: Option<&str>) -> &'static str {
    match value {
        Some("default" | "ask") => "ask",
        Some("read-only") => "read-only",
        Some("auto") => "auto",
        Some("full") => "full",
        _ => "auto",
    }
}

fn approval_mode(store: &SessionStore) -> String {
    normalize_approval_mode(last_setting(store, "approvalMode").as_deref()).to_owned()
}

fn normalize_agent_profile(value: &str) -> &'static str {
    match value {
        "minimal" => "minimal",
        "complex" => "complex",
        _ => "standard",
    }
}

fn is_agent_profile(value: Option<&str>) -> bool {
    matches!(value, Some("standard" | "minimal" | "complex"))
}

// ---------------------------------------------------------------------------
// provider（`readProvidersFromEnv` + magpie 覆盖层）
// ---------------------------------------------------------------------------

/// `readProvidersFromEnv()`：**每次请求重读环境变量**。
///
/// 契约钉住了这一点：同一个会话里连发两次 `PUT /session/model`，第二次落的仍是 env 里的
/// 基线模型（见 `tests/session_settings.rs` 的 `reasoning_effort_appends_a_second_entry`）。
/// 回合层读的是 `provider_registry`（`PUT` 会把热替换后的表写进去），两条路径刻意分开。
fn env_providers() -> Vec<Value> {
    let raw = std::env::var("MEOWCODE_PROVIDERS").unwrap_or_default();
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
}

/// `^https?:\/\/(127\.0\.0\.1|localhost|\[::1\])(:\d+)?(\/|$)`（大小写不敏感）。
fn is_loopback_base_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    else {
        return false;
    };
    let rest = if let Some(rest) = rest.strip_prefix("127.0.0.1") {
        rest
    } else if let Some(rest) = rest.strip_prefix("localhost") {
        rest
    } else if let Some(rest) = rest.strip_prefix("[::1]") {
        rest
    } else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') {
        return true;
    }
    let Some(port) = rest.strip_prefix(':') else {
        return false;
    };
    let digits = port.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let tail = &port[digits..];
    tail.is_empty() || tail.starts_with('/')
}

fn js_string_field(record: &Map<String, Value>, key: &str) -> String {
    record
        .get(key)
        .and_then(Value::as_str)
        .map(meow_store::js::trim_js)
        .unwrap_or_default()
        .to_owned()
}

/// `readMagpieProviders()`：只保留选择 provider / 落盘真正读到的字段
/// （id / model / baseUrl / protocol / enabled / reasoningEffort）。
fn magpie_providers() -> Vec<Value> {
    let Ok(file) = std::env::var("MEOWCODE_MAGPIE_FILE") else {
        return Vec::new();
    };
    if file.is_empty() {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(list) = root.get("providers").and_then(Value::as_array) else {
        return Vec::new();
    };
    let prefs = std::env::var("MEOWCODE_PROVIDER_PREFS")
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object);

    let mut out: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in list {
        let Some(record) = item.as_object() else {
            continue;
        };
        let id = js_string_field(record, "id");
        let model = js_string_field(record, "model");
        let base_url = js_string_field(record, "baseUrl");
        if !id.starts_with("magpie/")
            || seen.contains(&id)
            || model.is_empty()
            || !is_loopback_base_url(&base_url)
        {
            continue;
        }
        seen.push(id.clone());
        let mut provider = Map::new();
        provider.insert("id".to_owned(), Value::String(id.clone()));
        provider.insert("baseUrl".to_owned(), Value::String(base_url));
        provider.insert("model".to_owned(), Value::String(model));
        provider.insert(
            "protocol".to_owned(),
            Value::String("openai-chat-completions".to_owned()),
        );
        provider.insert(
            "enabled".to_owned(),
            Value::Bool(record.get("enabled").and_then(Value::as_bool) != Some(false)),
        );
        // `prefs[id]?.reasoningEffort || undefined`：空串不落键
        if let Some(effort) = prefs
            .as_ref()
            .and_then(|prefs| prefs.get(id.as_str()))
            .and_then(|preference| preference.get("reasoningEffort"))
            .filter(|effort| js_truthy(effort))
        {
            provider.insert("reasoningEffort".to_owned(), effort.clone());
        }
        out.push(Value::Object(provider));
    }
    out
}

/// `readProvidersFromEnv()`：env 列表 + magpie 覆盖层（同 id 后者胜）。
fn read_providers() -> Vec<Value> {
    let mut providers = env_providers();
    let magpie = magpie_providers();
    if magpie.is_empty() {
        return providers;
    }
    let ids: Vec<String> = magpie
        .iter()
        .filter_map(|provider| provider.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    providers.retain(|provider| {
        provider
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|id| !ids.iter().any(|magpie_id| magpie_id == id))
    });
    providers.extend(magpie);
    providers
}

fn provider_enabled(provider: &Value) -> bool {
    provider.get("enabled").and_then(Value::as_bool) != Some(false)
}

/// `providers.find(item => item.id === providerId)`：严格字符串相等。
fn provider_index(providers: &[Value], id: Option<&Value>) -> Option<usize> {
    let id = id?.as_str()?;
    providers
        .iter()
        .position(|provider| provider.get("id").and_then(Value::as_str) == Some(id))
}

/// 根 runtime 的 `providerId` 初值（`server.ts:941` 的 `MEOWCODE_PROVIDER_ID`）。
fn configured_provider_index(providers: &[Value]) -> Option<usize> {
    let id = std::env::var("MEOWCODE_PROVIDER_ID").unwrap_or_default();
    providers
        .iter()
        .position(|provider| provider.get("id").and_then(Value::as_str) == Some(id.as_str()))
}

/// `activeProvider()`：配置项（启用）→ 第一个启用的 → 配置项 → 列表第一个。
fn resolve_active(providers: &[Value], configured: Option<usize>) -> Option<usize> {
    if let Some(index) = configured
        && provider_enabled(&providers[index])
    {
        return Some(index);
    }
    providers
        .iter()
        .position(provider_enabled)
        .or(configured)
        .or(if providers.is_empty() { None } else { Some(0) })
}

fn active_provider() -> Option<Value> {
    let providers = read_providers();
    let configured = configured_provider_index(&providers);
    resolve_active(&providers, configured).map(|index| providers[index].clone())
}

// ---------------------------------------------------------------------------
// 设置条目（键序 = Node 对象字面量的顺序）
// ---------------------------------------------------------------------------

/// `{ ...fields }`：`undefined` 的键在 `JSON.stringify` 里被丢掉。
fn settings_value(fields: &[(&str, JsValue)]) -> JsValue {
    let mut object = JsObject::new();
    for (key, value) in fields {
        if matches!(value, JsValue::Undefined) {
            continue;
        }
        object.set(*key, value.clone());
    }
    JsValue::Object(object)
}

fn field_of(provider: &Value, key: &str) -> JsValue {
    provider.get(key).map_or(JsValue::Undefined, to_js)
}

/// `setApprovalMode` 的落盘对象：`approvalMode, providerId, model`。
fn approval_settings(mode: &str, provider: &Value) -> JsValue {
    settings_value(&[
        ("approvalMode", JsValue::from(mode)),
        ("providerId", field_of(provider, "id")),
        ("model", field_of(provider, "model")),
    ])
}

/// `persistSessionSettings` 的落盘对象：`approvalMode, providerId, model[, reasoningEffort]`。
fn persist_settings(approval: &str, provider: &Value) -> JsValue {
    let effort = provider
        .get("reasoningEffort")
        .filter(|effort| js_truthy(effort))
        .map_or(JsValue::Undefined, to_js);
    settings_value(&[
        ("approvalMode", JsValue::from(approval)),
        ("providerId", field_of(provider, "id")),
        ("model", field_of(provider, "model")),
        ("reasoningEffort", effort),
    ])
}

fn mode_settings(mode: &str) -> JsValue {
    settings_value(&[("mode", JsValue::from(mode))])
}

fn profile_settings(profile: &str) -> JsValue {
    // 切档位 = 回到该档位的图：自定义架构选择作废，写空串才能盖掉更早的选择。
    settings_value(&[
        ("agentProfile", JsValue::from(profile)),
        ("harnessArchitecture", JsValue::from("")),
    ])
}

fn architecture_settings(architecture: &str) -> JsValue {
    settings_value(&[("harnessArchitecture", JsValue::from(architecture))])
}

/// `ensureModeContext` 追加的正文：`<前缀> (supersedes earlier mode notes):\n<模式指令>`。
fn mode_note_text(mode: &str) -> String {
    let prompt = if mode == "plan" {
        PLAN_MODE_PROMPT
    } else {
        GOAL_MODE_PROMPT
    };
    format!("{MODE_NOTE_PREFIX} {mode} (supersedes earlier mode notes):\n{prompt}")
}

// ---------------------------------------------------------------------------
// 模式注记（`ensureModeContext`）
// ---------------------------------------------------------------------------

/// `findLastSummaryIndex`：最后一个压缩点。
fn last_summary_index(entries: &[JsValue]) -> Option<usize> {
    entries.iter().rposition(|entry| {
        matches!(
            entry_type(entry).as_deref(),
            Some("compaction_summary" | "native_compaction")
        )
    })
}

/// JS 严格相等（只覆盖 JSON 会出现的类型）。
fn js_strict_eq(left: Option<&JsValue>, right: Option<&JsValue>) -> bool {
    match (left, right) {
        (None, None) | (None, Some(JsValue::Undefined)) | (Some(JsValue::Undefined), None) => true,
        (Some(left), Some(right)) => match (left, right) {
            (JsValue::Undefined, JsValue::Undefined) | (JsValue::Null, JsValue::Null) => true,
            (JsValue::Bool(left), JsValue::Bool(right)) => left == right,
            (JsValue::Number(left), JsValue::Number(right)) => left == right,
            (JsValue::String(left), JsValue::String(right)) => left == right,
            _ => false,
        },
        _ => false,
    }
}

/// `canReplayNativeCompaction`：协议 / 模型 / 端点都要和当前 provider 严格相等。
fn can_replay_native(native: &JsValue, provider: &Value) -> bool {
    let protocol = match provider.get("protocol") {
        None | Some(Value::Null) => JsValue::from("openai-chat-completions"),
        Some(protocol) => to_js(protocol),
    };
    let model = provider.get("model").map_or(JsValue::Undefined, to_js);
    let endpoint = provider
        .get("baseUrl")
        .and_then(Value::as_str)
        .map_or(JsValue::Undefined, |base_url| {
            JsValue::from(base_url.trim_end_matches('/'))
        });
    js_strict_eq(native.get("protocol"), Some(&protocol))
        && js_strict_eq(native.get("model"), Some(&model))
        && js_strict_eq(native.get("endpoint"), Some(&endpoint))
}

/// `session.nativeCompactionReplayable`：最后一个压缩点是原生压缩时，只有当前 provider
/// 能原样回放它才从压缩点之后重放，否则退回完整历史（`session-store.ts:1621-1625`）。
fn native_compaction_replayable(entries: &[JsValue]) -> bool {
    let Some(index) = last_summary_index(entries) else {
        return true;
    };
    if entry_type(&entries[index]).as_deref() != Some("native_compaction") {
        return true;
    }
    let (Some(native), Some(provider)) = (entries[index].get("native"), active_provider()) else {
        return false;
    };
    can_replay_native(native, &provider)
}

/// `entry.keepRecentMessages` 之类的数值字段：非 number 按 0（Node 那边是 `?? 0`）。
fn number_of(value: Option<&JsValue>) -> f64 {
    match value {
        Some(JsValue::Number(number)) => *number,
        _ => 0.0,
    }
}

fn message_has_prefix(entry: &JsValue, prefix: &str) -> bool {
    let Some(message) = entry.get("message") else {
        return false;
    };
    let is_user = message
        .get("role")
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
        .as_deref()
        == Some("user");
    is_user
        && message
            .get("content")
            .and_then(JsValue::as_string)
            .is_some_and(|content| content.to_string_lossy().starts_with(prefix))
}

fn content_has_prefix(entry: &JsValue, prefix: &str) -> bool {
    entry
        .get("content")
        .and_then(JsValue::as_string)
        .is_some_and(|content| content.to_string_lossy().starts_with(prefix))
}

/// 可见历史里是否已有该模式的注记（`ensureModeContext` 的 `visible`）。
///
/// 口径与 `effectiveMessages` 一致：最后一个压缩点之后 + 压缩摘要的保留段；原生压缩点
/// 不可回放时退回完整历史。摘要载体本身是 `Earlier conversation summary:`，不会命中前缀。
fn has_mode_note(entries: &[JsValue], mode: &str, native_replayable: bool) -> bool {
    let prefix = format!("{MODE_NOTE_PREFIX} {mode}");
    let summary = last_summary_index(entries);
    let start = match summary {
        None => 0,
        Some(index) => {
            if entry_type(&entries[index]).as_deref() == Some("native_compaction") {
                if native_replayable { index + 1 } else { 0 }
            } else {
                index + 1
            }
        }
    };
    if let Some(index) = summary
        && entry_type(&entries[index]).as_deref() == Some("compaction_summary")
    {
        let keep = number_of(entries[index].get("keepRecentMessages"));
        if keep >= 1.0 {
            let before: Vec<&JsValue> = entries[..index]
                .iter()
                .filter(|entry| entry_type(entry).as_deref() == Some("message"))
                .collect();
            let take = (keep as usize).min(before.len());
            for entry in &before[before.len() - take..] {
                if message_has_prefix(entry, &prefix) {
                    return true;
                }
            }
        }
    }
    for entry in &entries[start..] {
        match entry_type(entry).as_deref() {
            Some("message") => {
                if message_has_prefix(entry, &prefix) {
                    return true;
                }
            }
            Some("context_note") => {
                return content_has_prefix(entry, &prefix);
            }
            _ => {}
        }
    }
    false
}

fn mode_note_needed(store: &SessionStore, mode: &str) -> bool {
    if mode == "default" {
        return false;
    }
    let entries = store.entries();
    let replayable = native_compaction_replayable(entries);
    !has_mode_note(entries, mode, replayable)
}

// ---------------------------------------------------------------------------
// 事件
// ---------------------------------------------------------------------------

fn event_mode(mode: &str) -> EventSessionMode {
    match mode {
        "plan" => EventSessionMode::Plan,
        "goal" => EventSessionMode::Goal,
        _ => EventSessionMode::Default,
    }
}

fn event_profile(profile: &str) -> EventAgentProfileId {
    match profile {
        "minimal" => EventAgentProfileId::Minimal,
        "complex" => EventAgentProfileId::Complex,
        _ => EventAgentProfileId::Standard,
    }
}

fn publish(state: &AppState, event: MeowEvent) {
    if let Ok(value) = serde_json::from_str::<Value>(&event.to_json_string()) {
        state.inner.events.publish(&value);
    }
}

// ---------------------------------------------------------------------------
// PUT /session/permissions  (server.ts:3456)
// ---------------------------------------------------------------------------

/// `PUT /session/permissions { mode }` → `200 { mode }`。
///
/// Node 先在内存里归一化（`default` → `ask`），再落盘 `approvalMode/providerId/model`；
/// 没有当前会话时只改内存、不落盘。Rust 没有内存态：有会话就写盘，没有就只回 200。
pub async fn session_permissions_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "mode") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mode = value.get("mode");
    if !matches!(
        mode.and_then(Value::as_str),
        Some("default" | "read-only" | "ask" | "auto" | "full")
    ) {
        return invalid_request(format!(
            "mode must be \"read-only\", \"ask\", \"auto\", or \"full\", got {}",
            js_text(mode)
        ));
    }
    let normalized = normalize_approval_mode(mode.and_then(Value::as_str));

    let Some(mut store) = load_current(&state) else {
        return mode_response(normalized);
    };
    // `activeProvider()` 在 append 之前调用；没有配置任何 provider 时 Node 抛错（400）。
    let Some(provider) = active_provider() else {
        let _ = store.close();
        return invalid_request("No configured model provider.");
    };
    let _ = store.append_session_settings(&approval_settings(normalized, &provider));
    let _ = store.flush();
    let _ = store.close();
    mode_response(normalized)
}

/// `GET /session/permissions` → `200 { mode }`（`server.ts:3472`）。
pub async fn session_permissions_get(State(state): State<AppState>) -> Response {
    let mode = match load_current(&state) {
        Some(mut store) => {
            let mode = approval_mode(&store);
            let _ = store.close();
            mode
        }
        // 没有会话 = Node 新 runtime 的默认值
        None => "auto".to_owned(),
    };
    mode_response(&mode)
}

// ---------------------------------------------------------------------------
// PUT /session/mode  (server.ts:3670)
// ---------------------------------------------------------------------------

/// `PUT /session/mode { mode }` → `200 { mode }`。
///
/// 落盘 `{ mode }`；切到 plan/goal 且可见历史里没有该模式注记时，再追加一条
/// `context_note`。最后广播 `session_mode`（Node 在 append 之后无条件 emit）。
pub async fn session_mode_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "mode") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mode = value.get("mode");
    if !matches!(
        mode.and_then(Value::as_str),
        Some("default" | "plan" | "goal")
    ) {
        return invalid_request(format!(
            "mode must be \"default\", \"plan\", or \"goal\", got {}",
            js_text(mode)
        ));
    }
    let normalized = match mode.and_then(Value::as_str) {
        Some("plan") => "plan",
        Some("goal") => "goal",
        _ => "default",
    };
    let Some(mut store) = load_current(&state) else {
        return mode_response(normalized);
    };
    let session_id = store.id().unwrap_or_default();
    let needs_note = mode_note_needed(&store, normalized);
    let _ = store.append_session_settings(&mode_settings(normalized));
    if needs_note {
        let _ = store.append_context_note(mode_note_text(normalized), "plan");
    }
    let _ = store.flush();
    let _ = store.close();

    publish(
        &state,
        MeowEvent::new(EventPayload::SessionModeEvent(SessionModeEvent {
            session_id,
            mode: event_mode(normalized),
        })),
    );
    mode_response(normalized)
}

// ---------------------------------------------------------------------------
// PUT /session/agent-profile  (server.ts:3687)
// ---------------------------------------------------------------------------

/// `PUT /session/agent-profile { profile }` → `200 { profile }`。
pub async fn session_agent_profile_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "profile") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let profile = value.get("profile");
    if !is_agent_profile(profile.and_then(Value::as_str)) {
        return invalid_request(format!(
            "profile must be \"standard\", \"minimal\", or \"complex\", got {}",
            js_text(profile)
        ));
    }
    let normalized = normalize_agent_profile(profile.and_then(Value::as_str).unwrap_or_default());
    let Some(mut store) = load_current(&state) else {
        return profile_response(normalized);
    };
    let session_id = store.id().unwrap_or_default();
    let _ = store.append_session_settings(&profile_settings(normalized));
    let _ = store.flush();
    let _ = store.close();

    publish(
        &state,
        MeowEvent::new(EventPayload::AgentProfileEvent(AgentProfileEvent {
            session_id,
            profile: event_profile(normalized),
        })),
    );
    profile_response(normalized)
}

fn profile_response(profile: &str) -> Response {
    let mut object = JsObject::new();
    object.set("profile", JsValue::from(profile));
    json_object(StatusCode::OK, object)
}

// ---------------------------------------------------------------------------
// PUT /session/architecture  (server.ts:3704)
// ---------------------------------------------------------------------------

/// `PUT /session/architecture { id }` → `200 { architecture }`。
///
/// 只换图：`id` 为空串 = 回到档位图（落盘空串，响应回当前档位）。内置三档走
/// `/session/agent-profile`，这里拒绝。Node 不校验自定义架构文件是否存在。
pub async fn session_architecture_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "id") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let raw_id = match value.get("id") {
        Some(Value::String(text)) => meow_store::js::trim_js(text).to_owned(),
        _ => String::new(),
    };
    if !raw_id.is_empty() {
        if !is_architecture_id(&raw_id) {
            return invalid_request(format!("invalid architecture id: {raw_id}"));
        }
        if is_builtin_id(&raw_id) {
            return invalid_request(
                "builtin tiers are selected via agent-profile, not architecture",
            );
        }
    }

    if let Some(mut store) = load_current(&state) {
        let _ = store.append_session_settings(&architecture_settings(&raw_id));
        let _ = store.flush();
        let _ = store.close();
    }
    // `currentHarnessArchitecture` = `harnessArchitecture ?? agentProfile`；
    // 空串表示跟随档位，档位取会话里最后一条 agentProfile（没有就是 standard）。
    let architecture = if raw_id.is_empty() {
        meow_store::harness::current_agent_profile(state.inner.catalog.sessions_dir())
    } else {
        raw_id
    };
    let mut object = JsObject::new();
    object.set("architecture", JsValue::from(architecture));
    json_object(StatusCode::OK, object)
}

// ---------------------------------------------------------------------------
// PUT /session/model  (server.ts:5123)
// ---------------------------------------------------------------------------

/// `PUT /session/model { provider, modelId?, reasoningEffort? }` → `200 { success: true }`。
///
/// Node 的分支：
/// - 有 `modelId`（真值）= `setModel`：只校验 provider 存在（**不**看 enabled），改内存里的
///   `provider.model` 与 `this.providerId`，然后 `persistSessionSettings()` 落一条
///   `approvalMode/providerId/model[, reasoningEffort]`；
/// - 否则 = `setActiveProvider`：校验存在且未被停用，只改内存，**不落盘**；
/// - `reasoningEffort` 键存在时再走 `setReasoningEffort`：改该 provider 的思考强度并
///   `persistSessionSettings()` 再落一条（`null` / 空串 = 删除该键）。
///
/// Rust 没有 provider 内存态（服务商配置在桌面端），这里只复刻「校验 + 落盘」：provider
/// 列表取 `MEOWCODE_PROVIDERS` 启动值；`model` 用请求里的值覆盖到选中项上再按
/// `activeProvider()` 口径取「真正激活的那一家」——停用的目标会让落盘落到第一个启用的
/// provider，与 Node 的内存行为一致。
/// `GET /session/model`：当前会话记住的模型选择（渲染层切会话时用来恢复展示）。
///
/// Node 没有这条读路由；会话文件里的 `session_settings` 是事实来源。
pub async fn session_model_get(State(state): State<AppState>) -> Response {
    let mut object = JsObject::new();
    let store = load_current(&state);
    let field = |key: &str| match &store {
        Some(store) => last_setting(store, key)
            .map(|value| JsValue::from(value.as_str()))
            .unwrap_or(JsValue::Null),
        None => JsValue::Null,
    };
    object.set("providerId", field("providerId"));
    object.set("model", field("model"));
    object.set("reasoningEffort", field("reasoningEffort"));
    json_object(StatusCode::OK, object)
}

pub async fn session_model_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "modelId") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let provider_value = value.get("provider");
    let model_id = value.get("modelId");
    let has_model = model_id.is_some_and(js_truthy);

    let providers = read_providers();
    let Some(index) = provider_index(&providers, provider_value) else {
        return invalid_request(format!("Unknown provider: {}", js_text(provider_value)));
    };
    if !has_model && providers[index].get("enabled").and_then(Value::as_bool) == Some(false) {
        return invalid_request(format!("Provider is disabled: {}", js_text(provider_value)));
    }

    // `setModel`：目标 provider 的 model 被请求值覆盖（enabled 不变）。
    let mut working = providers.clone();
    if has_model && let (Some(model), Value::Object(provider)) = (model_id, &mut working[index]) {
        provider.insert("model".to_owned(), model.clone());
    }
    let Some(mut store) = load_current(&state) else {
        // 没有当前会话：Node 的运行时对象照样被改，只是没有落盘目标。
        synchronize_registry(&working, index, true);
        return success_response();
    };
    let approval = approval_mode(&store);
    let mut lines: Vec<JsValue> = Vec::new();
    if has_model && let Some(active) = resolve_active(&working, Some(index)) {
        lines.push(persist_settings(&approval, &working[active]));
    }
    // `setReasoningEffort`：真值写入、假值删除；随后按同一个 activeProvider 口径再落一条。
    // 顺序必须与 Node 一致——先 setModel 落一条，再改 effort 落第二条。
    if let Some(effort) = value.get("reasoningEffort") {
        match &mut working[index] {
            Value::Object(provider) if js_truthy(effort) => {
                provider.insert("reasoningEffort".to_owned(), effort.clone());
            }
            Value::Object(provider) => {
                provider.remove("reasoningEffort");
            }
            _ => {}
        }
        if let Some(active) = resolve_active(&working, Some(index)) {
            lines.push(persist_settings(&approval, &working[active]));
        }
    }
    // 只切服务商（无 modelId）也要记进会话：旧对话不应被新对话的选择带走。
    // 这是有意的产品口径，刻意偏离 Node「setActiveProvider 不落盘」。
    if !has_model && let Some(active) = resolve_active(&working, Some(index)) {
        lines.push(persist_settings(&approval, &working[active]));
    }
    // `setModel` 与 `setActiveProvider` 都会改 Node 的 `this.providerId`
    // （`runtime.ts:2665` / `:2680`）；只落下一条不切激活项，下一回合还会用旧模型。
    synchronize_registry(&working, index, true);
    for settings in &lines {
        let _ = store.append_session_settings(settings);
    }
    let _ = store.flush();
    let _ = store.close();
    success_response()
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

/// 把运行时服务商表同步成 `working`（Node 的 `setModel` / `setReasoningEffort` 改的是
/// runtime 里的对象；不同步就会出现「落盘成功、回合还用旧表」）。
///
/// 激活项：`setModel` / `setActiveProvider` 都会把 `this.providerId` 指到目标
/// （`runtime.ts:2665` / `:2680`）；单独的 `setReasoningEffort` 不动它。
fn synchronize_registry(working: &[Value], index: usize, switch_active: bool) {
    let requested = working[index]
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    crate::provider_registry::replace(
        working.to_vec(),
        switch_active.then_some(requested).flatten(),
    );
}

/// 六条设置路由。挂进 `lib.rs::build` 的 `.merge(...)` 由主会话做（见 handoff）。
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/session/permissions",
            get(session_permissions_get).put(session_permissions_put),
        )
        .route("/session/mode", put(session_mode_put))
        .route("/session/agent-profile", put(session_agent_profile_put))
        .route("/session/architecture", put(session_architecture_put))
        .route(
            "/session/model",
            get(session_model_get).put(session_model_put),
        )
}

// ---------------------------------------------------------------------------
// 单测：纯函数（键序 / 校验 / 注记判定 / provider 选择）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Value {
        serde_json::from_str(text).expect("valid json value")
    }

    /// 会话条目按 `meow_session::json` 的类型构造（`has_mode_note` 读的就是它）。
    fn entry(text: &str) -> JsValue {
        JsValue::parse(text).expect("valid js value")
    }

    fn text_of(value: &JsValue) -> String {
        value.stringify().expect("serializable")
    }

    #[test]
    fn approval_settings_keep_the_node_key_order() {
        let provider = parsed(r#"{"id":"p1","model":"m1"}"#);
        assert_eq!(
            text_of(&approval_settings("ask", &provider)),
            r#"{"approvalMode":"ask","providerId":"p1","model":"m1"}"#
        );
    }

    #[test]
    fn persist_settings_append_reasoning_effort_only_when_truthy() {
        let provider = parsed(r#"{"id":"p1","model":"m1","reasoningEffort":"high"}"#);
        assert_eq!(
            text_of(&persist_settings("auto", &provider)),
            r#"{"approvalMode":"auto","providerId":"p1","model":"m1","reasoningEffort":"high"}"#
        );
        let empty = parsed(r#"{"id":"p1","model":"m1","reasoningEffort":""}"#);
        assert_eq!(
            text_of(&persist_settings("auto", &empty)),
            r#"{"approvalMode":"auto","providerId":"p1","model":"m1"}"#
        );
    }

    #[test]
    fn profile_and_architecture_settings_write_empty_architecture() {
        assert_eq!(
            text_of(&profile_settings("minimal")),
            r#"{"agentProfile":"minimal","harnessArchitecture":""}"#
        );
        assert_eq!(
            text_of(&architecture_settings("")),
            r#"{"harnessArchitecture":""}"#
        );
        assert_eq!(text_of(&mode_settings("goal")), r#"{"mode":"goal"}"#);
    }

    #[test]
    fn mode_note_text_matches_the_node_prompts_verbatim() {
        let plan = mode_note_text("plan");
        assert!(plan.starts_with(
            "Runtime context: [mode] plan (supersedes earlier mode notes):\nPlan mode is active for this session.\n"
        ));
        assert!(plan.ends_with("Do not implement anything in this mode."));
        // Node 的 `PLAN_MODE_PROMPT.length`：逐字复制，长度是最后一道保险
        assert_eq!(PLAN_MODE_PROMPT.chars().count(), 1088);

        let goal = mode_note_text("goal");
        assert!(goal.starts_with(
            "Runtime context: [mode] goal (supersedes earlier mode notes):\nGoal mode is active for this session."
        ));
        assert!(goal.ends_with("state what is done, what remains, and what you need."));
        assert_eq!(GOAL_MODE_PROMPT.chars().count(), 853);
    }

    #[test]
    fn approval_mode_normalization_matches_node() {
        assert_eq!(normalize_approval_mode(Some("default")), "ask");
        assert_eq!(normalize_approval_mode(Some("read-only")), "read-only");
        assert_eq!(normalize_approval_mode(Some("bogus")), "auto");
        assert_eq!(normalize_approval_mode(None), "auto");
    }

    #[test]
    fn error_text_uses_js_string_coercion() {
        assert_eq!(js_text(None), "undefined");
        assert_eq!(js_text(Some(&Value::Null)), "null");
        assert_eq!(js_text(Some(&Value::String("x".into()))), "x");
        assert_eq!(js_text(Some(&serde_json::json!(["a", null, 2]))), "a,,2");
        assert_eq!(
            js_text(Some(&serde_json::json!({"a": 1}))),
            "[object Object]"
        );
    }

    #[test]
    fn mode_notes_are_found_in_messages_and_context_notes_only_for_user() {
        let entries = vec![
            entry(
                r#"{"type":"message","message":{"role":"assistant","content":"Runtime context: [mode] plan x"}}"#,
            ),
            entry(r#"{"type":"message","message":{"role":"user","content":"hello"}}"#),
        ];
        assert!(!has_mode_note(&entries, "plan", true));

        let entries = vec![entry(
            r#"{"type":"context_note","source":"plan","content":"Runtime context: [mode] plan (supersedes earlier mode notes):\nx"}"#,
        )];
        assert!(has_mode_note(&entries, "plan", true));
        assert!(!has_mode_note(&entries, "goal", true));

        let entries = vec![entry(
            r#"{"type":"message","message":{"role":"user","content":"Runtime context: [mode] goal y"}}"#,
        )];
        assert!(has_mode_note(&entries, "goal", true));
    }

    #[test]
    fn mode_notes_respect_the_last_compaction_point() {
        // 注记在压缩点之前、又不在保留段里：不可见，需要重挂。
        let old_note = entry(
            r#"{"type":"context_note","source":"plan","content":"Runtime context: [mode] plan z"}"#,
        );
        let reminder = entry(r#"{"type":"message","message":{"role":"user","content":"later"}}"#);
        let summary =
            entry(r#"{"type":"compaction_summary","summary":"s","keepRecentMessages":1}"#);
        let entries = vec![old_note.clone(), reminder.clone(), summary.clone()];
        assert!(!has_mode_note(&entries, "plan", true));

        // 保留段最后 1 条是 user 消息形态的注记：可见。
        let keep_note = entry(
            r#"{"type":"message","message":{"role":"user","content":"Runtime context: [mode] plan kept"}}"#,
        );
        let entries = vec![reminder, keep_note, summary.clone()];
        assert!(has_mode_note(&entries, "plan", true));

        // 原生压缩点：可回放时只看它之后的条目；不可回放时退回完整历史。
        let native = entry(r#"{"type":"native_compaction","summary":"s","native":{}}"#);
        let entries = vec![old_note, native];
        assert!(!has_mode_note(&entries, "plan", true));
        assert!(has_mode_note(&entries, "plan", false));
    }

    #[test]
    fn native_replay_requires_protocol_model_and_trimmed_endpoint() {
        let native = entry(
            r#"{"protocol":"openai-responses","model":"gpt","endpoint":"http://127.0.0.1:1/v1"}"#,
        );
        let provider = serde_json::json!({
            "protocol": "openai-responses",
            "model": "gpt",
            "baseUrl": "http://127.0.0.1:1/v1///",
        });
        assert!(can_replay_native(&native, &provider));
        let other = serde_json::json!({
            "protocol": "openai-responses",
            "model": "other",
            "baseUrl": "http://127.0.0.1:1/v1",
        });
        assert!(!can_replay_native(&native, &other));
        // 缺 protocol 时按 openai-chat-completions 比
        let chat =
            entry(r#"{"protocol":"openai-chat-completions","model":"m","endpoint":"http://x"}"#);
        let provider = serde_json::json!({"model": "m", "baseUrl": "http://x"});
        assert!(can_replay_native(&chat, &provider));
    }

    fn providers(text: &str) -> Vec<Value> {
        serde_json::from_str(text).expect("provider list")
    }

    #[test]
    fn active_provider_falls_back_like_node() {
        let list = providers(r#"[{"id":"a","enabled":false},{"id":"b"},{"id":"c"}]"#);
        // 配置项停用 → 第一个启用的
        assert_eq!(resolve_active(&list, Some(0)), Some(1));
        // 配置项启用 → 就是它
        assert_eq!(resolve_active(&list, Some(2)), Some(2));
        // 全部停用 → 配置项本身
        let disabled = providers(r#"[{"id":"a","enabled":false},{"id":"b","enabled":false}]"#);
        assert_eq!(resolve_active(&disabled, Some(1)), Some(1));
        // 没有配置项 → 第一个
        assert_eq!(resolve_active(&list, None), Some(1));
        assert_eq!(resolve_active(&[], None), None);
    }

    #[test]
    fn provider_lookup_is_strict_string_equality() {
        let list = providers(r#"[{"id":"p1"},{"id":2}]"#);
        assert_eq!(
            provider_index(&list, Some(&Value::String("p1".into()))),
            Some(0)
        );
        assert_eq!(provider_index(&list, Some(&Value::Number(2.into()))), None);
        assert_eq!(provider_index(&list, None), None);
    }

    #[test]
    fn loopback_urls_follow_the_magpie_regex() {
        for url in [
            "http://127.0.0.1:8080/v1",
            "https://localhost",
            "https://[::1]:1/",
            "HTTP://LOCALHOST/x",
        ] {
            assert!(is_loopback_base_url(url), "{url}");
        }
        for url in [
            "http://localhost.evil/x",
            "http://localhost:abc",
            "http://10.0.0.1:8080",
            "ftp://localhost",
        ] {
            assert!(!is_loopback_base_url(url), "{url}");
        }
    }

    #[test]
    fn truthiness_matches_js() {
        assert!(!js_truthy(&Value::Null));
        assert!(!js_truthy(&Value::Bool(false)));
        assert!(!js_truthy(&serde_json::json!(0)));
        assert!(!js_truthy(&Value::String(String::new())));
        assert!(js_truthy(&serde_json::json!([])));
        assert!(js_truthy(&Value::String("0".into())));
    }

    #[test]
    fn architecture_ids_use_the_shared_harness_predicate() {
        assert!(is_architecture_id("custom-1"));
        assert!(!is_architecture_id("Custom-1"));
        assert!(!is_architecture_id(""));
        assert!(!is_architecture_id(&"a".repeat(65)));
        assert!(is_builtin_id("standard"));
        assert!(!is_builtin_id("custom-1"));
    }
}
