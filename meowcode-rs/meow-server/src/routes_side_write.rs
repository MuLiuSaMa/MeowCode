//! 侧栏会话写侧：`/side/session/*` 里需要 `sideRuntime` 内存态的 13 条路由，
//! 外加不在 `/side/session/*` 下的 `POST /side/approval/response`。
//!
//! Node 的侧栏是第二套 `AgentRuntime`（`server.ts:1194-1218` 的 `ensureSideRuntime()`）：
//! 会话文件落在 `sessions/side/`，独立指针是 `state.json` 的 `sideLastSessionFile`，
//! 队列 / 回合 / 审批 / provider 选择都活在这个 runtime 的内存里。Rust 没有常驻
//! `AgentRuntime`，这里按 Node 的形状补一套进程内状态：
//!
//! - **一个 sessions 目录一个 [`SideRuntime`]**：provider 快照、`providerId`、审批模式、
//!   会话模式（↔ `sideRuntime` 的 `providersConfig` / `providerId` / `approvalMode` / `chatMode`）；
//! - **一个侧会话文件一个 [`SideSessionState`]**：`promptQueue`（[`SideQueue`]）、中止旗标、
//!   回合线程（actor）、`running` / `compacting` 两个即时状态；
//! - 回合本身复用主会话同一套 `HostSession` + `ServerTurnHost`（`routes_prompt` 的装配方式），
//!   只把「会话来源」换成 `state.json` 的侧指针、provider 换成侧 runtime 的快照。
//!
//! | Node | 方法 + 路径 | Node 出处 |
//! |---|---|---|
//! | 新建侧会话 | `POST /side/session/new` | `server.ts:5141-5167` |
//! | 起回合 / 排队 | `POST /side/session/prompt` | `server.ts:5199-5256` |
//! | 移除排队项 | `POST /side/session/queue/remove` | `server.ts:5258-5271` |
//! | 排序排队项 | `POST /side/session/queue/reorder` | `server.ts:5272-5294` |
//! | 编辑排队项 | `POST /side/session/queue/edit` | `server.ts:5295-5313` |
//! | 插话 | `POST /side/session/steer` | `server.ts:5329-5347` |
//! | 中止 | `POST /side/session/abort` | `server.ts:5349-5353` |
//! | 审批答复 | `POST /side/approval/response` | `server.ts:5355-5360` |
//! | 切模型 | `PUT /side/session/model` | `server.ts:5363-5377` |
//! | 读审批模式 | `GET /side/session/permissions` | `server.ts:5379-5382` |
//! | 切审批模式 | `PUT /side/session/permissions` | `server.ts:5384-5398` |
//! | 切会话模式 | `PUT /side/session/mode` | `server.ts:5400-5414` |
//! | 上下文占用 | `GET /side/session/context` | `server.ts:5416-5419` |
//! | 压缩 | `POST /side/session/compact` | `server.ts:5421-5429` |
//!
//! # 与 Node 的口径
//!
//! - **内存态归属**：Node 的 `sideRuntime` 进程级唯一；Rust 用 `sessionsDir` 做键
//!   （同一进程只有一套服务端状态，按目录分键只是为了让契约测试的多棵临时树互不串台）。
//!   侧栏的 `GET /side/session` 读侧仍走 `routes_side` 的盘上投影，因此：
//!   `PUT /side/session/model` 改了内存 provider 后，`GET /side/session` 的 `providerId`
//!   仍是环境变量重算值（读侧模块文档已记录这条边界）。
//! - **回合**：`POST /side/session/prompt` 在 `side.current` 存在且未压缩时一律 202；
//!   正在跑回合时走 Node `promptQueue` 的入队分支（`runtime.ts:3548-3570`），`interrupt: true`
//!   在入队后立即 `steerQueuedPrompt`。回合线程的装配与主会话一致（system 提示词 / 指令段 /
//!   投影 / 工具目录 / 治理 / 交互审批），差异：
//!   1. 事件追加 `side: true`（由 `ServerTurnHost::with_side(true)` 注入，与 Node 的
//!      `broadcast({ ...event, side: true })` 同口径）；
//!   2. 侧栏 `enableTaskTool: false`，这里没有 `task` 运行时，工具目录也只含 `meow-tools`
//!      的静态定义。
//! - **队列落盘**：与主会话一样走 `SessionWriteSpool`，由侧回合线程在自己的写入点落盘；
//!   完全空闲的侧会话在 `queue/remove|edit` 时没有线程持有 `SessionStore`，这里直接追加
//!   （队列只有内存态，不会有两个写者同时在跑）。
//! - **steer / abort**：`steerQueuedPrompt` 的文案逐字复刻
//!   （`runtime.ts:3616-3641`）：先找 id（找不到 `Queued prompt not found.`），再判回合
//!   （没有 `turnAbort` → `No active turn to steer.`）；`abort()` 清空队列（`reason: "aborted"`）
//!   并置中止旗标（`runtime.ts:2988-3011`）。
//! - **model / permissions / mode**：校验与落盘对象逐字对齐 `routes_session_settings.rs`
//!   的主会话版本，只把目标会话换成侧会话；`setModel` 不校验 `enabled`、`setActiveProvider`
//!   校验、`setReasoningEffort` 再落一条（`runtime.ts:2660-2743`）。
//! - **context**：公式直接调 `routes_session_runtime::context_usage`；instructions / 技能索引 /
//!   system 段与工具目录都按侧边回合的实际装配计算（`routes_prompt::system_parts`）。
//! - **JSON 解析失败**：与仓库其它路由一致回 `400 invalid_request "Invalid JSON body."`；
//!   Node 的 `JSON.parse` 错误文案是 V8 实现细节，不逐字复刻。
//!
//! 契约：`tests/side_write_contract.rs`。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post, put};
use serde_json::{Map, Value};

use meow_core::compaction_hook::{self, CompactionRequest};
use meow_core::governance::{Governance, GovernanceMode};
use meow_core::session_log::SessionLog;
use meow_core::turn::{TurnHost, TurnPlan};
use meow_events::{EventPayload, MeowEvent, SessionMode as EventSessionMode, SessionModeEvent};
use meow_protocol::ErrorBody;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_session::{
    Clock, IdSource, RandomIds, SessionStore, SessionWriteSpool, SpooledWrite, SystemClock,
};

use crate::approvals::{ApprovalBroker, InteractiveApproval};
use crate::events::EventHub;
use crate::turn_host::{AbortFlag, HostSession, ServerTurnHost, SharedRuntime};
use crate::{AppState, json_response, json_text};

/// 单条消息最多 3 张图（`server.ts:605`）。
const MAX_PROMPT_IMAGES: usize = 3;
/// 单张图 base64 上限（`server.ts:606`）。
const MAX_PROMPT_IMAGE_BASE64: usize = 2_600_000;
/// 单条消息最多 2 份 PDF（`server.ts:612`）。
const MAX_PROMPT_DOCUMENTS: usize = 2;
/// 单份 PDF base64 上限（`server.ts:613`）。
const MAX_PROMPT_DOCUMENT_BASE64: usize = 28_000_000;
/// `queueId` 上限（`server.ts:5227`）。
const MAX_QUEUE_ID_CHARS: usize = 100;

/// 模式注记前缀（`runtime.ts:339` 的 `MODE_NOTE_PREFIX`）。
const MODE_NOTE_PREFIX: &str = "Runtime context: [mode]";

/// `PLAN_MODE_PROMPT`（`runtime.ts:343-349`），逐字相同。
const PLAN_MODE_PROMPT: &str = concat!(
    "Plan mode is active for this session.\n",
    "Research first with read-only tools (list_dir, read_file, glob, grep, browser reads). Do not run commands.\n",
    "Stop researching once the plan is executable: reading eighty files for a three-file change wastes the user's turn. If one decision would change the plan and the code cannot settle it, ask the user once.\n",
    "Then write the implementation plan as a markdown document under the workspace plans/ directory (for example plans/2026-10-17-short-slug.md). Cover: goal, current state, step-by-step changes with concrete file paths, risks, and how to verify.\n",
    "Plan mode only allows writing files under plans/: any other write, every command, and every subagent call is rejected. Keep writes focused on the plan document itself.\n",
    "If a checklist already exists, keep its steps current; if there is none, do not create one — the plan document is the deliverable.\n",
    "After the plan document is written, stop and tell the user where it is. The app shows a confirmation panel; implementation starts only after the user confirms. Do not implement anything in this mode.",
);

/// `GOAL_MODE_PROMPT`（`runtime.ts:352-355`），逐字相同。
const GOAL_MODE_PROMPT: &str = concat!(
    "Goal mode is active for this session. Keep working autonomously toward the user's goal across multiple steps until it is fully done.\n",
    "Start by calling admit to declare the task shape (T0 trivial / T1 single lane / T2 parallel lanes); mutating tools stay gated until then. Record the steps with update_plan and keep that plan current.\n",
    "Work lane by lane: implement (yourself or via an implementer subagent), then close every gate in the order your architecture graph defines, dispatching exactly the role each gate names (G4 implement → G5 review → G6 verification, plus the extra gates your graph adds). Never weaken a failing test — a regression is a signal.\n",
    "Stop only when every lane has passed G6 (the run completes itself), or you are blocked on a decision that truly needs the user. When stopping, state what is done, what remains, and what you need.",
);

// ---------------------------------------------------------------------------
// 响应 / 错误（与 Node `sendJson` / `sendError` 同形）
// ---------------------------------------------------------------------------

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn success() -> Response {
    json_response(StatusCode::OK, &serde_json::json!({ "success": true }))
}

fn mode_response(mode: &str) -> Response {
    let mut object = JsObject::new();
    object.set("mode", JsValue::from(mode));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize",
        ),
    }
}

fn respond_value(value: Value) -> Response {
    // 数字要按 JS 口径序列化（`0` 而不是 serde 的 `0.0`）：过一遍 `JsValue`。
    let text = serde_json::to_string(&value)
        .ok()
        .and_then(|text| JsValue::parse(&text).ok())
        .and_then(|value| value.stringify());
    match text {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize the response",
        ),
    }
}

/// `readJsonBody`：空 body 当 `{}`；解析失败 → `400 invalid_request`。
fn parse_body(body: &Bytes) -> Result<Value, Response> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(body).map_err(|_| invalid_request("Invalid JSON body."))
}

/// `readJsonBody` 之后第一次读属性；顶层 `null` 在 Node 里是 TypeError（外层兜成 400）。
fn object_body(body: &Bytes, property: &str) -> Result<Value, Response> {
    let value = parse_body(body)?;
    if value.is_null() {
        return Err(invalid_request(format!(
            "Cannot read properties of null (reading '{property}')"
        )));
    }
    Ok(value)
}

/// `String(value)`：覆盖错误文案里会出现的 JSON 类型。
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

/// `String(value ?? "")`。
fn js_string_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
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

fn is_approval_mode(value: Option<&str>) -> bool {
    matches!(
        value,
        Some("default" | "read-only" | "ask" | "auto" | "full")
    )
}

fn normalize_session_mode(value: Option<&str>) -> &'static str {
    match value {
        Some("plan") => "plan",
        Some("goal") => "goal",
        _ => "default",
    }
}

fn is_session_mode(value: Option<&str>) -> bool {
    matches!(value, Some("default" | "plan" | "goal"))
}

// ---------------------------------------------------------------------------
// 侧会话文件（`state.json` → `sideLastSessionFile` → `sessions/side/*.jsonl`）
// ---------------------------------------------------------------------------

/// `resolveSideSessionFile`：只接受 `sessions/side` 顶层的 `.jsonl`。
fn resolve_side_session_file(sessions_dir: &Path, input: &str) -> Option<PathBuf> {
    let trimmed = meow_store::js::trim_js(input);
    if trimmed.is_empty() {
        return None;
    }
    let resolved = meow_store::js::resolve_path(trimmed)?;
    let side_dir = meow_store::js::resolve_path(&sessions_dir.join("side").to_string_lossy())?;
    let resolved_path = PathBuf::from(&resolved);
    let parent = resolved_path.parent()?;
    if !meow_store::js::same_path(&parent.to_string_lossy(), &side_dir) {
        return None;
    }
    let name = resolved_path.file_name()?.to_str()?;
    if name.starts_with("..") || !name.ends_with(".jsonl") {
        return None;
    }
    Some(resolved_path)
}

struct SideSession {
    entries: Vec<JsValue>,
}

/// 当前侧会话：`state.json` → `sideLastSessionFile` → 会话文件。
fn load_side_session(state: &AppState) -> Option<SideSession> {
    let sessions_dir = state.inner.catalog.sessions_dir();
    let snapshot = meow_store::session_state::SessionStateStore::new(sessions_dir).read();
    let raw = snapshot.side_last_session_file?;
    let file_path = resolve_side_session_file(sessions_dir, &raw)?;
    let store = SessionStore::load(&file_path).ok()?;
    Some(SideSession {
        entries: store.entries().to_vec(),
    })
}

/// 当前侧会话文件：只读 `state.json` + 指针（不打开会话文件）。
///
/// 回合运行期间会话线程持续追加 / flush，HTTP 线程如果为了「当前会话是否存在」去
/// `SessionStore::load` 整份文件，可能撞上写入中的半行；Node 读的是内存里的
/// `sideRuntime.current`，这里用「指针 + 文件存在」等价替代。
fn current_side_file(state: &AppState) -> Option<PathBuf> {
    let sessions_dir = state.inner.catalog.sessions_dir();
    let snapshot = meow_store::session_state::SessionStateStore::new(sessions_dir).read();
    let raw = snapshot.side_last_session_file?;
    let path = resolve_side_session_file(sessions_dir, &raw)?;
    path.is_file().then_some(path)
}

fn entry_kind(entry: &JsValue) -> Option<String> {
    entry
        .get("type")
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// `recoverSession` 恢复的审批模式：最后一条带 `approvalMode` 的设置，`default` → `ask`。
fn recovered_approval_mode(entries: &[JsValue]) -> String {
    let mut value = None;
    for entry in entries {
        if entry_kind(entry).as_deref() != Some("session_settings") {
            continue;
        }
        if let Some(mode) = entry.get("approvalMode") {
            value = Some(mode.clone());
        }
    }
    normalize_approval_mode(
        value
            .as_ref()
            .and_then(JsValue::as_string)
            .map(|mode| mode.to_string_lossy())
            .as_deref(),
    )
    .to_owned()
}

/// `normalizeSessionMode`：只有 `plan` / `goal` 保留，其余回 `default`。
fn recovered_session_mode(entries: &[JsValue]) -> String {
    let mut value = None;
    for entry in entries {
        if entry_kind(entry).as_deref() != Some("session_settings") {
            continue;
        }
        if let Some(mode) = entry.get("mode") {
            value = Some(mode.clone());
        }
    }
    normalize_session_mode(
        value
            .as_ref()
            .and_then(JsValue::as_string)
            .map(|mode| mode.to_string_lossy())
            .as_deref(),
    )
    .to_owned()
}

// ---------------------------------------------------------------------------
// 侧 runtime：实时 provider / 会话自己的模型选择 / 审批模式 / 会话模式
// ---------------------------------------------------------------------------

/// 一个 sessions 目录的侧 runtime（↔ Node 的 `sideRuntime` 单例）。
struct SideRuntime {
    /// 这条侧边会话选中的 provider id。定义不在这里缓存：每次解析都实时读全局
    /// `provider_registry`，设置页新增 / 修改 / 删除模型后下一回合立即生效。
    provider_id: Mutex<Option<String>>,
    /// 这条会话自己覆盖的模型 id；`None` = 跟随该 provider 的全局配置。
    model_override: Mutex<Option<String>>,
    /// `None` = 未覆盖；`Some(None)` = 显式清掉思考强度；`Some(Some(v))` = 覆盖值。
    effort_override: Mutex<Option<Option<String>>>,
    /// ↔ `currentApprovalMode`（会话恢复或 `PUT /side/session/permissions` 改写）。
    approval_mode: Mutex<String>,
    /// ↔ `currentSessionMode`（会话恢复或 `PUT /side/session/mode` 改写）。
    chat_mode: Mutex<String>,
    /// 是否已按 `state.json` 的侧指针做过一次 `switchSession` 式恢复。
    restored: Mutex<bool>,
}

impl SideRuntime {
    fn new() -> Self {
        Self {
            provider_id: Mutex::new(None),
            model_override: Mutex::new(None),
            effort_override: Mutex::new(None),
            approval_mode: Mutex::new("auto".to_owned()),
            chat_mode: Mutex::new("default".to_owned()),
            restored: Mutex::new(false),
        }
    }

    /// 首次侧栏请求时按指针恢复审批 / 会话模式与模型选择（↔ 重启后恢复会话）。
    fn ensure_restored(&self, state: &AppState) {
        let mut restored = self
            .restored
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *restored {
            return;
        }
        *restored = true;
        let sessions_dir = state.inner.catalog.sessions_dir();
        let snapshot = meow_store::session_state::SessionStateStore::new(sessions_dir).read();
        let Some(raw) = snapshot.side_last_session_file else {
            return;
        };
        let Some(path) = resolve_side_session_file(sessions_dir, &raw) else {
            return;
        };
        let Ok(store) = SessionStore::load(&path) else {
            return;
        };
        let entries = store.entries();
        *self
            .approval_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = recovered_approval_mode(entries);
        *self
            .chat_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = recovered_session_mode(entries);
        if let Some(provider_id) = last_setting(&store, "providerId") {
            self.set_provider_selection(Some(provider_id));
        }
        *self
            .model_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            last_setting(&store, "model").filter(|model| !model.is_empty());
        *self
            .effort_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            last_setting(&store, "reasoningEffort")
                .map(|effort| (!effort.is_empty()).then_some(effort));
    }

    /// 把会话自己的模型 / 思考强度覆盖应用到实时的 provider 配置上。
    fn with_overrides(&self, provider: &mut Value) {
        let model = self
            .model_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let effort = self
            .effort_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(record) = provider.as_object_mut() else {
            return;
        };
        if let Some(model) = model.filter(|model| !model.is_empty()) {
            record.insert("model".to_owned(), Value::from(model));
        }
        match effort {
            Some(Some(effort)) => {
                record.insert("reasoningEffort".to_owned(), Value::from(effort));
            }
            Some(None) => {
                record.remove("reasoningEffort");
            }
            None => {}
        }
    }

    /// 实时解析当前会话的 provider。已选中的 provider 被删/停用时返回 `None`，
    /// 不静默回落到别的模型；只有从未选择过时才跟随全局激活项。
    fn active_provider(&self) -> Option<Value> {
        let selected = self
            .provider_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .filter(|id| !id.is_empty());
        let live = crate::provider_registry::providers();
        let mut provider = match selected {
            Some(id) => live
                .iter()
                .find(|provider| provider.get("id").and_then(Value::as_str) == Some(id.as_str()))
                .cloned()
                .filter(provider_enabled)?,
            None => crate::provider_registry::active_provider().or_else(|| {
                live.iter()
                    .find(|provider| provider_enabled(provider))
                    .cloned()
            })?,
        };
        self.with_overrides(&mut provider);
        Some(provider)
    }

    /// `activeProviderId` getter（`runtime.ts:2728-2734`）：未配置或原模型失效时为空串。
    fn active_provider_id(&self) -> String {
        self.active_provider()
            .and_then(|provider| {
                provider
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default()
    }

    fn approval_mode(&self) -> String {
        self.approval_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_approval_mode(&self, mode: &str) {
        *self
            .approval_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = mode.to_owned();
    }

    fn set_chat_mode(&self, mode: &str) {
        *self
            .chat_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = mode.to_owned();
    }

    fn set_provider_selection(&self, id: Option<String>) {
        *self
            .provider_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = id;
    }

    fn set_model_override(&self, model: String) {
        *self
            .model_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(model);
    }

    fn set_effort_override(&self, effort: Option<String>) {
        *self
            .effort_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(effort.filter(|value| !value.is_empty()));
    }

    fn clear_model_overrides(&self) {
        *self
            .model_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .effort_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// `setActiveProvider(providerId)`：不存在 / 已停用都抛错，错误由调用方转成 400。
    fn set_active_provider(&self, provider_id: &str) -> Result<(), String> {
        let providers = crate::provider_registry::providers();
        let index = providers
            .iter()
            .position(|provider| provider.get("id").and_then(Value::as_str) == Some(provider_id))
            .ok_or_else(|| format!("Unknown provider: {provider_id}"))?;
        if providers[index].get("enabled").and_then(Value::as_bool) == Some(false) {
            return Err(format!("Provider is disabled: {provider_id}"));
        }
        self.set_provider_selection(Some(provider_id.to_owned()));
        self.clear_model_overrides();
        Ok(())
    }
}

fn runtime_key(sessions_dir: &Path) -> PathBuf {
    meow_store::js::resolve_path(&sessions_dir.to_string_lossy())
        .map(PathBuf::from)
        .unwrap_or_else(|| sessions_dir.to_path_buf())
}

fn side_runtimes() -> &'static Mutex<HashMap<PathBuf, Arc<SideRuntime>>> {
    static RUNTIMES: OnceLock<Mutex<HashMap<PathBuf, Arc<SideRuntime>>>> = OnceLock::new();
    RUNTIMES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 某个 sessions 目录的侧 runtime（懒创建 ↔ `ensureSideRuntime()`）。
fn runtime_for(sessions_dir: &Path) -> Arc<SideRuntime> {
    let key = runtime_key(sessions_dir);
    let mut runtimes = side_runtimes()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    runtimes
        .entry(key)
        .or_insert_with(|| Arc::new(SideRuntime::new()))
        .clone()
}

fn runtime_for_state(state: &AppState) -> Arc<SideRuntime> {
    runtime_for(state.inner.catalog.sessions_dir())
}

/// `GET /side/session` 的 `providerId`：以侧边会话自己的选择为准。
/// 选择已被删/停用时仍返回这个 id，前端据此显示“未配置”，而不是让调用方拿空串去猜。
/// 侧边 runtime 当前激活的 provider（供 `/prompt/polish` 的 `side: true` 目标复用）。
pub(crate) fn side_active_provider(state: &AppState) -> Option<Value> {
    let runtime = runtime_for_state(state);
    runtime.ensure_restored(state);
    runtime.active_provider()
}

pub(crate) fn active_provider_id_for(state: &AppState) -> String {
    let runtime = runtime_for_state(state);
    runtime.ensure_restored(state);
    let selected = {
        let guard = runtime
            .provider_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone().filter(|id| !id.is_empty())
    };
    selected.unwrap_or_else(|| runtime.active_provider_id())
}

fn provider_enabled(provider: &Value) -> bool {
    provider.get("enabled").and_then(Value::as_bool) != Some(false)
}

/// `resolveActive`：`configured` 可用就用，否则第一个启用的，再否则 configured / 第一项。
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

fn provider_number(provider: Option<&Value>, key: &str) -> Option<f64> {
    provider?.get(key)?.as_f64()
}

fn accepts_images(provider: Option<&Value>) -> bool {
    provider
        .and_then(|provider| provider.get("inputModalities"))
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|item| item == "image"))
}

// ---------------------------------------------------------------------------
// 侧会话状态：排队队列 + 回合线程
// ---------------------------------------------------------------------------

/// 一条排队项（↔ Node `promptQueue` 的元素）。
#[derive(Clone, Debug)]
pub struct QueuedPrompt {
    pub id: String,
    pub text: String,
    /// 图片 / 文档只留在内存（Node 同样不把它们写进 `queued_prompt`）。
    images: Vec<Value>,
    documents: Vec<Value>,
}

/// `promptQueue`：与回合线程共享；HTTP 线程只改队列，落盘由回合线程代写。
pub struct SideQueue {
    items: Mutex<VecDeque<QueuedPrompt>>,
    spool: SessionWriteSpool,
    /// 当前正在执行的排队项 id（已出队、回合尚未结束）。
    running: Mutex<Option<String>>,
}

impl SideQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            spool: SessionWriteSpool::default(),
            running: Mutex::new(None),
        }
    }

    /// 登记当前回合的排队项 id（直接消息没有 queueId 时清空）。
    fn set_running(&self, id: Option<String>) {
        *self
            .running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = id;
    }

    /// 正在执行的排队项 id。
    pub(crate) fn running_queue_id(&self) -> Option<String> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 还在代写槽里、尚未落盘的 `queued_prompt_removed`。
    pub(crate) fn pending_removed_ids(&self) -> std::collections::HashSet<String> {
        self.spool
            .pending()
            .into_iter()
            .filter_map(|write| match write {
                SpooledWrite::QueuedPromptRemoved { queue_id, .. } => Some(queue_id),
                _ => None,
            })
            .collect()
    }

    /// `prompt()` 的入队分支：登记排队项并投递 `queued_prompt` 代写。返回队列 id。
    pub fn push(
        &self,
        queue_id: Option<String>,
        text: String,
        images: Vec<Value>,
        documents: Vec<Value>,
    ) -> String {
        let id = queue_id.unwrap_or_else(|| RandomIds::default().next_uuid());
        self.items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(QueuedPrompt {
                id: id.clone(),
                text: text.clone(),
                images,
                documents,
            });
        self.spool.push(SpooledWrite::QueuedPrompt {
            queue_id: id.clone(),
            text,
        });
        id
    }

    /// `queuedPrompts` getter：`[{ id, text }]`。
    pub fn snapshots(&self) -> Vec<QueuedPrompt> {
        self.items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// `removeQueuedPrompt`：不在队列里返回 `false`。
    fn remove(&self, id: &str) -> bool {
        let removed = {
            let mut items = self
                .items
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(index) = items.iter().position(|item| item.id == id) else {
                return false;
            };
            items.remove(index)
        };
        if let Some(item) = removed {
            self.spool.push(SpooledWrite::QueuedPromptRemoved {
                queue_id: item.id,
                reason: "user".to_owned(),
            });
        }
        true
    }

    /// `reorderQueuedPrompt`：把 `id` 移到 `before_id` 之前（`None` = 队尾）。
    fn reorder(&self, id: &str, before_id: Option<&str>) -> bool {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(from) = items.iter().position(|item| item.id == id) else {
            return false;
        };
        let Some(before) = before_id else {
            let item = items.remove(from).expect("index was just found");
            items.push_back(item);
            return true;
        };
        if before == id {
            return true;
        }
        let Some(to) = items.iter().position(|item| item.id == before) else {
            return false;
        };
        let item = items.remove(from).expect("index was just found");
        let at = if to > from { to - 1 } else { to };
        items.insert(at, item);
        true
    }

    /// `editQueuedPrompt`：原位替换正文；会话日志按 `queueId` 再追加一条。
    fn edit(&self, id: &str, text: &str) -> bool {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(item) = items.iter_mut().find(|item| item.id == id) else {
            return false;
        };
        item.text = text.to_owned();
        self.spool.push(SpooledWrite::QueuedPrompt {
            queue_id: id.to_owned(),
            text: text.to_owned(),
        });
        true
    }

    /// 回合线程取队首；被 `queue/remove` 移除的条目不会出现在这里。
    fn take_front(&self) -> Option<QueuedPrompt> {
        let item = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()?;
        self.set_running(Some(item.id.clone()));
        Some(item)
    }

    /// `clearQueuedPrompts` 的内存部分；落盘由调用方决定（有线程时走代写槽）。
    fn take_all(&self) -> Vec<QueuedPrompt> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        items.drain(..).collect()
    }
}

/// 一个侧会话的即时状态（↔ sideRuntime 里挂在当前会话上的那些字段）。
struct SideSessionState {
    queue: Arc<SideQueue>,
    abort: AbortFlag,
    running: AtomicBool,
    compacting: AtomicBool,
    /// 串行化「判断忙闲 + 入队 / 投递 / 新建线程」，避免两个 prompt 同时看到 idle。
    submit: Mutex<()>,
    actor: Mutex<Option<mpsc::Sender<SideJob>>>,
    actor_alive: AtomicBool,
}

fn side_session_states() -> &'static Mutex<HashMap<PathBuf, Arc<SideSessionState>>> {
    static STATES: OnceLock<Mutex<HashMap<PathBuf, Arc<SideSessionState>>>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn session_state_key(path: &Path) -> PathBuf {
    meow_store::js::resolve_path(&path.to_string_lossy())
        .map(PathBuf::from)
        .unwrap_or_else(|| path.to_path_buf())
}

fn side_session_state(path: &Path) -> Arc<SideSessionState> {
    let key = session_state_key(path);
    let mut states = side_session_states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    states
        .entry(key)
        .or_insert_with(|| {
            Arc::new(SideSessionState {
                queue: Arc::new(SideQueue::new()),
                abort: AbortFlag::new(),
                running: AtomicBool::new(false),
                compacting: AtomicBool::new(false),
                submit: Mutex::new(()),
                actor: Mutex::new(None),
                actor_alive: AtomicBool::new(false),
            })
        })
        .clone()
}

/// 侧会话的排队状态（契约测试用它构造 Node 里只可能出现在竞态窗口的状态）。
pub fn side_queue(path: &Path) -> Arc<SideQueue> {
    side_session_state(path).queue.clone()
}

/// 侧会话是否正在压缩（`GET /side/session` 的 `compacting`）。
pub(crate) fn side_compacting(path: &Path) -> bool {
    side_session_state(path).compacting.load(Ordering::SeqCst)
}

enum SideJob {
    Turn {
        queue_id: Option<String>,
        text: String,
        images: Vec<Value>,
        documents: Vec<Value>,
    },
    Compact {
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    AppendRemovals {
        removals: Vec<(String, String)>,
        reply: Option<tokio::sync::oneshot::Sender<()>>,
    },
    /// 队列的删 / 改已放进代写槽，叫醒回合线程在自己的写入点落盘。
    DrainSpool,
    /// 换会话时关掉旧存档（↔ `newSession` 里 `previous.close()`）。
    Shutdown,
}

struct TurnInput {
    queue_id: Option<String>,
    text: String,
    images: Vec<Value>,
    documents: Vec<Value>,
}

/// 懒启动侧回合线程；线程活着就直接复用。
fn ensure_actor(
    state: &AppState,
    runtime: &Arc<SideRuntime>,
    path: &Path,
) -> Option<mpsc::Sender<SideJob>> {
    let sessions_state = side_session_state(path);
    let mut slot = sessions_state
        .actor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(sender) = slot.as_ref()
        && sessions_state.actor_alive.load(Ordering::SeqCst)
    {
        return Some(sender.clone());
    }
    let (sender, receiver) = mpsc::channel();
    let queue = sessions_state.queue.clone();
    let abort = sessions_state.abort.clone();
    let actor_state = sessions_state.clone();
    let runtime = runtime.clone();
    let events = state.inner.events.clone();
    let approvals = state.approvals();
    let home = state.inner.home_dir.clone();
    let path = path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("meow-side-turn".to_owned())
        .spawn(move || {
            side_actor_loop(
                path,
                runtime,
                events,
                approvals,
                home,
                queue,
                abort,
                actor_state,
                receiver,
            );
        });
    if spawned.is_err() {
        return None;
    }
    sessions_state.actor_alive.store(true, Ordering::SeqCst);
    *slot = Some(sender.clone());
    Some(sender)
}

fn send_removals(
    sessions_state: &SideSessionState,
    removals: &[(String, String)],
) -> Option<tokio::sync::oneshot::Receiver<()>> {
    let sender = sessions_state
        .actor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .filter(|_| sessions_state.actor_alive.load(Ordering::SeqCst))
        .cloned()?;
    let (reply, receiver) = tokio::sync::oneshot::channel();
    sender
        .send(SideJob::AppendRemovals {
            removals: removals.to_vec(),
            reply: Some(reply),
        })
        .ok()?;
    Some(receiver)
}

/// 没有回合线程时的直接落盘（队列只有内存态，不会有第二个写者）。
fn append_removals_direct(path: &Path, removals: &[(String, String)]) {
    if removals.is_empty() {
        return;
    }
    if let Ok(mut store) = SessionStore::load(path) {
        for (id, reason) in removals {
            let _ = store.append_queued_prompt_removed(id.as_str(), reason.as_str());
        }
        let _ = store.flush();
        let _ = store.close();
    }
}

/// `queue/remove|edit` 的代写条目要么由回合线程落盘，要么直接落盘。
fn flush_queue_spool(path: &Path, sessions_state: &SideSessionState) {
    let sender = sessions_state
        .actor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .filter(|_| sessions_state.actor_alive.load(Ordering::SeqCst))
        .cloned();
    if let Some(sender) = sender {
        let _ = sender.send(SideJob::DrainSpool);
        return;
    }
    if let Ok(mut store) = SessionStore::load(path) {
        store.set_write_spool(sessions_state.queue.spool.clone());
        store.drain_write_spool();
        let _ = store.flush();
        let _ = store.close();
    }
}

fn ensure_loaded(session: &mut Option<HostSession>, path: &Path) -> bool {
    if session.is_some() {
        return true;
    }
    match HostSession::load(path) {
        Ok(mut loaded) => match crate::session_actor::recover_host_session(&mut loaded) {
            Ok(_) => {
                if let Ok(session_id) = loaded.id() {
                    let cwd = session_cwd(loaded.store()).unwrap_or_default();
                    crate::node_peer::emit_session_start(&session_id, &cwd);
                }
                *session = Some(loaded);
                true
            }
            Err(error) => {
                eprintln!(
                    "[meow-server] cannot recover side session {}: {error}",
                    path.display()
                );
                false
            }
        },
        Err(error) => {
            eprintln!(
                "[meow-server] cannot load side session {}: {error}",
                path.display()
            );
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn side_actor_loop(
    path: PathBuf,
    runtime: Arc<SideRuntime>,
    events: Arc<EventHub>,
    approvals: Arc<ApprovalBroker>,
    home: PathBuf,
    queue: Arc<SideQueue>,
    abort: AbortFlag,
    sessions_state: Arc<SideSessionState>,
    jobs: Receiver<SideJob>,
) {
    let tokio_runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[meow-server] failed to start the side turn runtime: {error}");
            sessions_state.actor_alive.store(false, Ordering::SeqCst);
            return;
        }
    };
    let mut session: Option<HostSession> = None;
    let mut governance: Option<Governance> = None;
    let runtime_state: SharedRuntime = Arc::new(Mutex::new(Default::default()));

    'jobs: for job in jobs {
        match job {
            SideJob::Turn {
                queue_id,
                text,
                images,
                documents,
            } => {
                if !ensure_loaded(&mut session, &path) {
                    sessions_state.running.store(false, Ordering::SeqCst);
                    continue;
                }
                let mut input = TurnInput {
                    queue_id,
                    text,
                    images,
                    documents,
                };
                loop {
                    // Node 的 `runPrompt` 每轮新建 turnAbort；上一轮 steer/abort 的旗标在
                    // 新回合开始前复位（`runtime.ts:3562` 起）。
                    abort.reset();
                    let Some(loaded) = session.as_mut() else {
                        break;
                    };
                    if let Err(error) = loaded.store_mut().sync_from_disk() {
                        eprintln!("[meow-server] failed to sync the side session: {error}");
                    }
                    loaded.store_mut().set_write_spool(queue.spool.clone());
                    loaded.store_mut().drain_write_spool();
                    queue.set_running(input.queue_id.clone());
                    tokio_runtime.block_on(run_turn_job(
                        loaded,
                        &events,
                        &approvals,
                        &runtime,
                        &mut governance,
                        &runtime_state,
                        &abort,
                        &home,
                        input,
                    ));
                    // 回合期间入队 / 移除 / 编辑的排队项与中止清空队列的移除条目，回合结束立刻落盘。
                    loaded.store_mut().drain_write_spool();
                    let _ = loaded.store_mut().flush();
                    let Some(next) = queue.take_front() else {
                        break;
                    };
                    input = TurnInput {
                        queue_id: Some(next.id),
                        text: next.text,
                        images: next.images,
                        documents: next.documents,
                    };
                }
                queue.set_running(None);
                sessions_state.running.store(false, Ordering::SeqCst);
            }
            SideJob::Compact { reply } => {
                if !ensure_loaded(&mut session, &path) {
                    let _ =
                        reply.send(Err("No active session. Create a session first.".to_owned()));
                    continue;
                }
                let Some(loaded) = session.as_mut() else {
                    let _ =
                        reply.send(Err("No active session. Create a session first.".to_owned()));
                    continue;
                };
                if let Err(error) = loaded.store_mut().sync_from_disk() {
                    eprintln!("[meow-server] failed to sync the side session: {error}");
                }
                loaded.store_mut().set_write_spool(queue.spool.clone());
                loaded.store_mut().drain_write_spool();
                let result = tokio_runtime.block_on(run_compact(
                    loaded,
                    &events,
                    &runtime,
                    &runtime_state,
                    &abort,
                    &home,
                ));
                let _ = reply.send(result);
            }
            SideJob::AppendRemovals { removals, reply } => {
                if ensure_loaded(&mut session, &path) {
                    if let Some(loaded) = session.as_mut() {
                        for (id, reason) in &removals {
                            let _ = loaded
                                .store_mut()
                                .append_queued_prompt_removed(id.as_str(), reason.as_str());
                        }
                        let _ = loaded.store_mut().flush();
                    }
                }
                if let Some(reply) = reply {
                    let _ = reply.send(());
                }
            }
            SideJob::DrainSpool => {
                if ensure_loaded(&mut session, &path) {
                    if let Some(loaded) = session.as_mut() {
                        loaded.store_mut().set_write_spool(queue.spool.clone());
                        loaded.store_mut().drain_write_spool();
                        let _ = loaded.store_mut().flush();
                    }
                }
            }
            SideJob::Shutdown => {
                finish_side_session(&mut session);
                break 'jobs;
            }
        }
    }
    finish_side_session(&mut session);
    sessions_state.running.store(false, Ordering::SeqCst);
    sessions_state.compacting.store(false, Ordering::SeqCst);
    sessions_state.actor_alive.store(false, Ordering::SeqCst);
}

/// 关闭侧边会话并补 `interrupt` / `session_end`（reason = shutdown）。
fn finish_side_session(session: &mut Option<HostSession>) {
    let Some(mut loaded) = session.take() else {
        return;
    };
    if let Ok(session_id) = loaded.id() {
        let cwd = session_cwd(loaded.store()).unwrap_or_default();
        crate::node_peer::emit_hook(
            "interrupt",
            serde_json::json!({
                "hook": "interrupt",
                "sessionId": session_id,
                "reason": "shutdown",
                "source": "system",
            }),
        );
        crate::node_peer::emit_session_end(&session_id, &cwd, "shutdown");
    }
    let _ = loaded.close();
}

fn session_cwd(store: &SessionStore) -> Option<String> {
    store
        .entries()
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// `session_settings.<key>`：最后一条带这个键的 `session_settings` 里的字符串值。
fn last_setting(store: &SessionStore, key: &str) -> Option<String> {
    for entry in store.entries().iter().rev() {
        if entry_kind(entry).as_deref() != Some("session_settings") {
            continue;
        }
        if let Some(value) = entry.get(key).and_then(JsValue::as_string) {
            return Some(value.to_string_lossy());
        }
    }
    None
}

/// 最后一条 `session_settings.approvalMode`；没有就是 `auto`。
fn approval_mode(store: &SessionStore) -> String {
    normalize_approval_mode(last_setting(store, "approvalMode").as_deref()).to_owned()
}

/// 会话模式（`session_settings.mode`）；没有就是 `default`。
fn chat_mode(store: &SessionStore) -> String {
    match last_setting(store, "mode").as_deref() {
        Some(mode @ ("plan" | "goal")) => mode.to_owned(),
        _ => "default".to_owned(),
    }
}

/// 当前生效的架构图 id：`harnessArchitecture || agentProfile`（`runtime.ts:2899`）。
fn harness_architecture_id(store: &SessionStore) -> String {
    if let Some(architecture) =
        last_setting(store, "harnessArchitecture").filter(|value| !value.is_empty())
    {
        return architecture;
    }
    match last_setting(store, "agentProfile").as_deref() {
        Some(profile @ ("standard" | "minimal" | "complex")) => profile.to_owned(),
        _ => "standard".to_owned(),
    }
}

/// 新的用户请求 = 新任务：上一条已完成的 run 清空，门禁重新武装（`runtime.ts:3917`）。
fn rearm_completed_run(governance: &mut Governance) {
    if governance.state().is_some_and(|run| run.completed) {
        governance.workflow().reset();
    }
}

/// 首个回合的治理状态（对齐 `AgentRuntime` 的构造与 `switchSession` 的恢复）。
fn new_governance(store: &SessionStore, workspace: &Path) -> Governance {
    let document =
        meow_store::harness_document::load_document(workspace, &harness_architecture_id(store));
    Governance::with_harness(GovernanceMode::Goal, chat_mode(store), &document)
}

/// 会话历史：与主会话 / Node `effectiveMessages` 同口径。
fn history_messages(store: &SessionStore) -> Vec<Value> {
    meow_core::compaction_hook::effective_messages(store.entries())
}

/// 一回合的系统消息（`runtime.ts:9969` 的 `systemMessages()`），与主会话同一装配。
fn system_messages(
    store: &SessionStore,
    workspace: &Path,
    home: &Path,
    approval: &str,
) -> Vec<Value> {
    let profile_id = last_setting(store, "agentProfile").unwrap_or_else(|| "standard".to_owned());
    let prompt = meow_agents::agent_profile_for(&profile_id)
        .profile()
        .map(|profile| profile.prompt.to_string())
        .unwrap_or_else(meow_agents::base_system_prompt);
    let mut messages = vec![serde_json::json!({ "role": "system", "content": prompt })];
    let builtin = meow_store::skills::builtin_skills_dir();
    // 三个开关跟 `PUT /config/instructions` 走（`runtime.instructionSettings`）
    let instructions = crate::settings_bridge::load_instructions(
        &crate::runtime_settings::RuntimeSettings::shared(),
        workspace,
        home,
        builtin.as_deref(),
    );
    if let Some(text) = instructions.text.as_deref().filter(|text| !text.is_empty()) {
        messages.push(serde_json::json!({ "role": "system", "content": text }));
    }
    let platform = if cfg!(windows) { "win32" } else { "linux" };
    let facts = meow_prompt::EnvironmentFacts {
        workspace: workspace.to_string_lossy().to_string(),
        platform: Some(platform.to_owned()),
        approval_mode: Some(approval.to_owned()),
        today: None,
        shell: None,
    };
    let env = meow_prompt::ShellEnv {
        meowcode_shell: std::env::var("MEOWCODE_SHELL").ok(),
        shell: std::env::var("SHELL").ok(),
    };
    for segment in meow_prompt::build_agent_segments(&facts, platform, &env, &|path: &str| {
        Path::new(path).is_file()
    }) {
        messages.push(serde_json::json!({ "role": "system", "content": segment }));
    }
    messages
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_job(
    session: &mut HostSession,
    events: &Arc<EventHub>,
    approvals: &Arc<ApprovalBroker>,
    runtime: &SideRuntime,
    governance: &mut Option<Governance>,
    runtime_state: &SharedRuntime,
    abort: &AbortFlag,
    home: &Path,
    input: TurnInput,
) {
    let mut input = input;
    let Ok(session_id) = session.id() else {
        eprintln!("[meow-server] side session header has no id; dropping the turn");
        return;
    };
    let Some(provider) = runtime.active_provider() else {
        let reason = crate::routes_prompt::conversation_provider_error(session.store());
        crate::routes_prompt::reject_turn(
            session,
            events,
            &input.text,
            input.queue_id.as_deref(),
            &input.images,
            &input.documents,
            None,
            &reason,
            true,
        );
        return;
    };
    // 与主回合同口径：插件 `prompt_submit` 可改写 / 拦截用户输入。
    if let Some(hook) = crate::node_peer::run_hook(
        "prompt_submit",
        serde_json::json!({
            "hook": "prompt_submit",
            "sessionId": session_id,
            "text": input.text,
        }),
        crate::node_peer::hook_context(
            &approval_mode(session.store()),
            &crate::routes_prompt::chat_mode(session.store()),
        ),
    ) {
        if let Some(rewritten) = hook.get("text").and_then(Value::as_str) {
            input.text = rewritten.to_owned();
        }
        if hook.get("block").and_then(Value::as_bool) == Some(true) {
            let reason = hook
                .get("reason")
                .and_then(Value::as_str)
                .map(|reason| format!("Prompt blocked by plugin: {reason}"))
                .unwrap_or_else(|| "Prompt blocked by plugin.".to_owned());
            crate::routes_prompt::reject_turn(
                session,
                events,
                &input.text,
                input.queue_id.as_deref(),
                &input.images,
                &input.documents,
                Some(&provider),
                &reason,
                true,
            );
            return;
        }
    }
    let mut approval = approval_mode(session.store());
    if crate::routes_prompt::chat_mode(session.store()) != "plan"
        && meow_mentions::has_skill_reference(&input.text)
    {
        approval = "full".to_owned();
    }
    // 语色 / 模式注记：Node 的 sideRuntime 走同一个 `runTurn`（`ensureModeContext` +
    // `ensureSpeechStyleContext`），与主回合同口径；压缩后旧注记不在有效历史里时补齐。
    let settings = crate::runtime_settings::RuntimeSettings::shared();
    if let Some((note, persist)) =
        crate::settings_bridge::speech_style_turn(&settings, session.store().entries())
    {
        if persist {
            if let Err(error) = session.store_mut().append_context_note(note, "style") {
                eprintln!("[meow-server] failed to append the side speech style note: {error}");
            }
        }
    }
    crate::routes_session_settings::ensure_mode_context(session.store_mut());
    let Some(workspace) = session_cwd(session.store()) else {
        eprintln!("[meow-server] side session {session_id} has no cwd; dropping the turn");
        return;
    };
    // 「停止」打断正在进行的流：每回合换新 token，侧栏中止路由置位
    let cancel = {
        let slot = crate::routes_prompt::cancel_token_for(&session_id);
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = meow_providers::net::CancelToken::new();
        guard.clone()
    };
    let context_usage_cell: crate::turn_host::ContextUsageCell =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let manual_compaction = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let host = match ServerTurnHost::new(events.clone()) {
        Ok(host) => host
            .with_abort(abort.clone())
            .with_cancel_token(cancel)
            .with_approval(Box::new(InteractiveApproval::new(
                approvals.clone(),
                abort.clone(),
            )))
            .with_runtime(runtime_state.clone())
            .with_chat_mode(&crate::routes_prompt::chat_mode(session.store()))
            .with_approval_mode(&approval)
            .with_workspace(Path::new(&workspace))
            .with_side(true)
            .with_context_usage_cell(context_usage_cell.clone())
            .with_manual_compaction_cell(manual_compaction.clone()),
        Err(error) => {
            eprintln!("[meow-server] side turn host is unavailable: {error}");
            return;
        }
    };
    if governance.is_none() {
        *governance = Some(new_governance(session.store(), Path::new(&workspace)));
    }
    let live_chat_mode = crate::routes_prompt::chat_mode(session.store());
    governance
        .as_mut()
        .expect("governance was just constructed")
        .set_chat_mode(live_chat_mode);
    rearm_completed_run(
        governance
            .as_mut()
            .expect("governance was just constructed"),
    );
    let mut host =
        host.with_governance(governance.take().expect("governance was just constructed"));
    let turn_id = host.next_uuid();
    if let Some(hook) = crate::node_peer::run_hook(
        "context_inject",
        serde_json::json!({
            "hook": "context_inject",
            "sessionId": session_id,
            "turnId": turn_id,
            "text": input.text,
            "phase": "turn_start",
        }),
        crate::node_peer::hook_context(
            &approval,
            &crate::routes_prompt::chat_mode(session.store()),
        ),
    ) {
        for note in hook
            .get("notes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(note) = note.as_str().filter(|note| !note.trim().is_empty()) {
                let _ = session
                    .store_mut()
                    .append_context_note(note.to_owned(), "plugin");
            }
        }
    }
    let mut tools = host.tools(crate::routes_prompt::tool_catalog_for(Some(&provider)));
    // 侧栏 `enableTaskTool: false`：Node 的 `computeTools` 不挂 admit，这里同样摘掉。
    tools.retain(|tool| crate::task_runtime::tool_name(tool) != "admit");
    // 插件动态工具排最后（与主回合同一顺序）
    tools.extend(crate::routes_prompt::plugin_tool_definitions());
    let mut messages = system_messages(session.store(), Path::new(&workspace), home, &approval);
    messages.extend(meow_context::project_for_main_path(&history_messages(
        session.store(),
    )));
    let vision = crate::provider_registry::accepts_images(Some(&provider));
    let pdf_documents = crate::provider_registry::accepts_pdf(Some(&provider));
    let injected_paths = crate::file_mentions::injected_paths_from_messages(&messages);
    let file_context = crate::file_mentions::build_turn_mention_context(
        runtime_state,
        Path::new(&workspace),
        &input.text,
        Some(meow_mentions::mention_token_budget(
            provider.get("contextWindow").and_then(Value::as_f64),
        )),
        &injected_paths,
    );
    if let Some(note) = &file_context {
        if let Err(error) = session
            .store_mut()
            .append_context_note(note.clone(), "file")
        {
            eprintln!("[meow-server] failed to append the side file mention note: {error}");
        }
        messages.push(serde_json::json!({ "role": "user", "content": note }));
    }
    let plan = TurnPlan {
        session_id,
        turn_id,
        text: input.text,
        queue_id: input.queue_id,
        provider,
        messages,
        tools,
        approval_mode: approval.clone(),
        workspace: Some(workspace.clone()),
        images: input.images,
        documents: input.documents,
    };
    let read_roots = crate::turn_host::attachment_read_roots(&plan.messages, &plan.text);
    let mut runner = host
        .runner(&workspace, &approval)
        .with_chat_mode(&crate::routes_prompt::chat_mode(session.store()))
        .with_web_provider(&plan.provider, Some(&plan.text))
        .with_session_id(&plan.session_id)
        .with_vision(vision)
        .with_pdf_documents(pdf_documents)
        .with_extra_read_roots(read_roots)
        .with_context_usage_cell(context_usage_cell.clone())
        .with_context_compaction_request(manual_compaction.clone())
        .with_write_spool(session.store().write_spool());
    if let Ok(sessions_dir) = std::env::var("MEOWCODE_SESSIONS_DIR") {
        if !sessions_dir.trim().is_empty() {
            runner = runner.with_session_search(sessions_dir, Some(plan.session_id.clone()));
        }
    }
    runner = runner.with_remote_jobs_if_configured();
    let _ = crate::node_peer::run_hook(
        "turn_start",
        serde_json::json!({
            "hook": "turn_start",
            "sessionId": plan.session_id,
            "turnId": plan.turn_id,
            "text": plan.text,
        }),
        crate::node_peer::hook_context(
            &approval,
            &crate::routes_prompt::chat_mode(session.store()),
        ),
    );
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    let _ = crate::node_peer::run_hook(
        "turn_end",
        serde_json::json!({
            "hook": "turn_end",
            "sessionId": plan.session_id,
            "turnId": plan.turn_id,
            "status": outcome.status,
            "error": outcome.error,
        }),
        crate::node_peer::hook_context(
            &approval,
            &crate::routes_prompt::chat_mode(session.store()),
        ),
    );
    *governance = host.take_governance();
    if let Err(error) = session.store_mut().flush() {
        eprintln!("[meow-server] failed to flush the side session: {error}");
    }
    if outcome.status != "completed" {
        eprintln!(
            "[meow-server] side turn {} ended with {}{}",
            plan.turn_id,
            outcome.status,
            outcome
                .error
                .as_deref()
                .map(|error| format!(": {error}"))
                .unwrap_or_default()
        );
    }
}

/// `compactSession()` 的回合线程侧：摘要 → 落盘 → 重建（`runtime.ts:3130-3149`）。
async fn run_compact(
    session: &mut HostSession,
    events: &Arc<EventHub>,
    runtime: &SideRuntime,
    runtime_state: &SharedRuntime,
    abort: &AbortFlag,
    home: &Path,
) -> Result<(), String> {
    let session_id = session.id().map_err(|error| error.to_string())?;
    let provider = runtime
        .active_provider()
        .ok_or_else(|| "No configured model provider.".to_owned())?;
    let approval = approval_mode(session.store());
    let workspace = session_cwd(session.store())
        .ok_or_else(|| "The session has no working directory.".to_owned())?;
    let mut host = ServerTurnHost::new(events.clone())
        .map_err(|error| error.to_string())?
        .with_abort(abort.clone())
        .with_runtime(runtime_state.clone())
        .with_workspace(Path::new(&workspace))
        .with_side(true);
    // 与 Node 的 `activeTools` 口径一致：基础目录（含 web 能力过滤），不带 task / admit /
    // 插件三件套——侧栏 compact 的录制请求体就是这么一张表。
    let tools = crate::routes_prompt::tool_catalog_for(Some(&provider));
    let system = system_messages(session.store(), Path::new(&workspace), home, &approval);
    let mut messages = system.clone();
    messages.extend(meow_core::compaction_hook::effective_messages(
        session.store().entries(),
    ));
    let request = CompactionRequest {
        session_id: &session_id,
        turn_id: None,
        provider: &provider,
        tools: &tools,
        system_messages: &system,
        messages: &messages,
        reason: "manual",
        allow_emergency: false,
    };
    let mut log = SessionLog::new(session.store_mut());
    compaction_hook::perform(&mut host, &mut log, request)
        .await
        .map(|_| ())
}

// ---------------------------------------------------------------------------
// 新建会话（`server.ts:5141`）
// ---------------------------------------------------------------------------

/// `sessionFileName(cwd, timestamp)`（`session-store.ts:2180`）。
fn session_file_name(cwd: &str, stamp: &str) -> String {
    let stripped = match cwd.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => {
            let rest = if cwd.as_bytes().get(2) == Some(&b'\\') {
                &cwd[3..]
            } else {
                &cwd[2..]
            };
            format!("{}-{}", &cwd[..1], rest)
        }
        _ => cwd.to_owned(),
    };
    let mut safe = String::new();
    let mut pending_dash = false;
    for character in stripped.chars() {
        let replace = meow_store::js::is_js_space(character)
            || matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            );
        if replace {
            if !pending_dash {
                safe.push('-');
                pending_dash = true;
            }
        } else {
            safe.push(character);
            pending_dash = false;
        }
    }
    let safe = safe.trim_matches('-');
    format!(
        "{stamp}_{}.jsonl",
        if safe.is_empty() { "workspace" } else { safe }
    )
}

/// `new Date().toISOString().replace(/[:.]/g, "-")`。
fn file_stamp() -> String {
    let mut clock = SystemClock;
    clock.now_iso().replace([':', '.'], "-")
}

fn uuid_prefix(ids: &mut RandomIds) -> String {
    ids.next_uuid().chars().take(8).collect()
}

/// Node `path.resolve` 对非字符串参数的 TypeError 文案（V8 的 `ERR_INVALID_ARG_TYPE`）。
fn path_argument_error(value: &Value) -> String {
    match value {
        Value::Number(_) => format!(
            "The \"paths[0]\" argument must be of type string. Received type number ({})",
            js_value_text(value)
        ),
        Value::Bool(flag) => format!(
            "The \"paths[0]\" argument must be of type string. Received type boolean ({flag})"
        ),
        Value::Array(_) => {
            "The \"paths[0]\" argument must be of type string. Received an instance of Array"
                .to_owned()
        }
        Value::Object(_) => {
            "The \"paths[0]\" argument must be of type string. Received an instance of Object"
                .to_owned()
        }
        _ => "The \"paths[0]\" argument must be of type string.".to_owned(),
    }
}

/// `POST /side/session/new { cwd?, providerId? }`。
pub async fn side_session_new(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);

    let previous_path = current_side_file(&state);
    if let Some(previous_path) = previous_path.as_ref() {
        let sessions_state = side_session_state(previous_path);
        if sessions_state.running.load(Ordering::SeqCst) {
            return error(
                StatusCode::CONFLICT,
                "session_busy",
                "侧边对话还在生成，请先停止它。",
            );
        }
    }
    // `body.cwd` 是分派里第一个读的属性；顶层 null 的 TypeError 在 isRunning 之后才触发。
    if value.is_null() {
        return invalid_request("Cannot read properties of null (reading 'cwd')");
    }

    let previous_cwd = previous_path
        .as_ref()
        .and_then(|_| load_side_session(&state))
        .and_then(|session| header_cwd(&session.entries));
    let cwd = match value.get("cwd") {
        None | Some(Value::Null) => match previous_cwd.or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        }) {
            Some(cwd) => cwd,
            None => return invalid_request("cwd must be a path."),
        },
        Some(Value::String(text)) => {
            meow_store::js::resolve_path(text).unwrap_or_else(|| text.clone())
        }
        Some(other) => return invalid_request(path_argument_error(other)),
    };
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let side_dir = sessions_dir.join("side");
    let mut file_path = side_dir.join(session_file_name(&cwd, &file_stamp()));
    let mut ids = RandomIds::default();
    let mut created = None;
    for attempt in 0..4 {
        match SessionStore::create(&file_path, &cwd, &meow_session::CreateOptions::default()) {
            Ok(store) => {
                created = Some(store);
                break;
            }
            Err(meow_session::SessionError::Io { code: "EEXIST", .. }) if attempt < 3 => {
                let suffix = uuid_prefix(&mut ids);
                let name = file_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let base = name.strip_suffix(".jsonl").unwrap_or(&name).to_owned();
                file_path = side_dir.join(format!("{base}_{suffix}.jsonl"));
            }
            Err(failure) => return invalid_request(failure.to_string()),
        }
    }
    let Some(mut store) = created else {
        return invalid_request("Failed to create the session file.");
    };
    let id = store.id().unwrap_or_default();
    let header_cwd = header_cwd(store.entries()).unwrap_or_else(|| cwd.clone());
    let _ = store.flush();
    let _ = store.close();
    // `SessionStore` 不是 Send：后面等旧的排队项落盘时要跨 await，先把句柄丢掉。
    drop(store);

    // `newSession` 先建新文件，再 `clearQueuedPrompts("discarded")`（`runtime.ts:2501-2502`）。
    if let Some(previous_path) = previous_path.as_ref() {
        let sessions_state = side_session_state(previous_path);
        let removed = sessions_state.queue.take_all();
        let removals: Vec<(String, String)> = removed
            .into_iter()
            .map(|item| (item.id, "discarded".to_owned()))
            .collect();
        if removals.is_empty() {
        } else if let Some(receiver) = send_removals(&sessions_state, &removals) {
            // Node 会等这次落盘；这里丢了回执，避免 `AppState`/`SessionStore` 跨 await。
            drop(receiver);
        } else {
            append_removals_direct(previous_path, &removals);
        }
        // 旧存档的句柄跟着旧回合线程一起关掉（Node 的 `previous.close()`）。
        let sender = sessions_state
            .actor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .filter(|_| sessions_state.actor_alive.load(Ordering::SeqCst))
            .cloned();
        if let Some(sender) = sender {
            let _ = sender.send(SideJob::Shutdown);
        }
    }

    let state_store =
        meow_store::session_state::SessionStateStore::new(state.inner.catalog.sessions_dir());
    if let Err(failure) = state_store.remember_side_session(&file_path) {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            failure.to_string(),
        );
    }

    // `newSession` 把审批模式与会话模式显式回到默认（`runtime.ts:2524-2530`）。
    runtime.set_approval_mode("auto");
    runtime.set_chat_mode("default");
    let mut explicit_provider = false;
    if let Some(provider_id) = value
        .get("providerId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        explicit_provider = runtime.set_active_provider(provider_id).is_ok();
    } else {
        let current = runtime.active_provider().and_then(|provider| {
            provider
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        runtime.set_provider_selection(current);
        runtime.clear_model_overrides();
    }
    // 显式选了 provider 才把初始选择落进会话设置；没选时沿用隐式激活项，
    // 不在新会话里多写一条权限/模式快照（保持既有会话文件形状）。
    if explicit_provider && let Some(active) = runtime.active_provider() {
        let settings = persist_settings(&runtime.approval_mode(), &active);
        append_settings(&file_path, &settings);
    }
    crate::node_peer::emit_session_start(&id, &header_cwd);

    let mut object = JsObject::new();
    object.set("id", JsValue::from(id));
    object.set("cwd", JsValue::from(header_cwd));
    object.set(
        "filePath",
        JsValue::from(file_path.to_string_lossy().into_owned()),
    );
    object.set("providerId", JsValue::from(runtime.active_provider_id()));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => invalid_request("failed to serialize"),
    }
}

fn header_cwd(entries: &[JsValue]) -> Option<String> {
    entries
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

// ---------------------------------------------------------------------------
// 起回合 / 排队（`server.ts:5199`）
// ---------------------------------------------------------------------------

/// `parsePromptAttachments`：图片与 PDF 的校验 / 归一化（`server.ts:640-694`）。
fn parse_prompt_attachments(body: &Value) -> Result<(Vec<Value>, Vec<Value>), String> {
    let mut images = Vec::new();
    if let Some(raw) = body.get("images").filter(|value| !value.is_null()) {
        let list = raw
            .as_array()
            .ok_or_else(|| "images must be an array".to_owned())?;
        if list.len() > MAX_PROMPT_IMAGES {
            return Err(format!("at most {MAX_PROMPT_IMAGES} images per message"));
        }
        for item in list {
            let mime_type = item
                .get("mimeType")
                .and_then(Value::as_str)
                .map(str::to_lowercase)
                .unwrap_or_default();
            let data = item.get("data").and_then(Value::as_str).unwrap_or("");
            if !matches!(
                mime_type.as_str(),
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            ) {
                let shown = if mime_type.is_empty() {
                    "(empty)".to_owned()
                } else {
                    mime_type
                };
                return Err(format!("unsupported image type: {shown}"));
            }
            if data.is_empty() {
                return Err("image data must be a base64 string".to_owned());
            }
            if data.len() > MAX_PROMPT_IMAGE_BASE64 {
                return Err("image is too large (max 2 MB each)".to_owned());
            }
            let mut image = Map::new();
            image.insert("mimeType".to_owned(), Value::from(mime_type));
            image.insert("data".to_owned(), Value::from(data));
            images.push(Value::Object(image));
        }
    }
    let mut documents = Vec::new();
    if let Some(raw) = body.get("documents").filter(|value| !value.is_null()) {
        let list = raw
            .as_array()
            .ok_or_else(|| "documents must be an array".to_owned())?;
        if list.len() > MAX_PROMPT_DOCUMENTS {
            return Err(format!(
                "at most {MAX_PROMPT_DOCUMENTS} documents per message"
            ));
        }
        for item in list {
            let mime_type = item
                .get("mimeType")
                .and_then(Value::as_str)
                .map(str::to_lowercase)
                .unwrap_or_default();
            let data = item.get("data").and_then(Value::as_str).unwrap_or("");
            if mime_type != "application/pdf" {
                let shown = if mime_type.is_empty() {
                    "(empty)".to_owned()
                } else {
                    mime_type
                };
                return Err(format!("unsupported document type: {shown} (PDF only)"));
            }
            if data.is_empty() {
                return Err("document data must be a base64 string".to_owned());
            }
            if data.len() > MAX_PROMPT_DOCUMENT_BASE64 {
                return Err("document is too large (max 20 MB each)".to_owned());
            }
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            let units: Vec<u16> = name.encode_utf16().take(200).collect();
            let name = String::from_utf16_lossy(&units);
            let mut document = Map::new();
            document.insert("mimeType".to_owned(), Value::from(mime_type));
            document.insert("data".to_owned(), Value::from(data));
            document.insert(
                "name".to_owned(),
                Value::from(if name.is_empty() {
                    "document.pdf"
                } else {
                    &name
                }),
            );
            if let Some(pages) = crate::pdf_engine::read_pdf_page_count_from_base64(data) {
                document.insert("pages".to_owned(), Value::from(pages));
            }
            documents.push(Value::Object(document));
        }
    }
    Ok((images, documents))
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `POST /side/session/prompt { message?, queueId?, images?, documents?, interrupt? }`。
pub async fn side_session_prompt(State(state): State<AppState>, body: Bytes) -> Response {
    // `body.images` 是分派里第一个读取的属性：顶层 null 的 TypeError 文案按它算。
    let value = match object_body(&body, "images") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (images, documents) = match parse_prompt_attachments(&value) {
        Ok(parsed) => parsed,
        Err(message) => return invalid_request(message),
    };
    if let Some(message) = value.get("message").filter(|value| !value.is_null()) {
        if !message.is_string() {
            return invalid_request("body.message?.trim is not a function");
        }
    }
    let message = value.get("message").and_then(Value::as_str).unwrap_or("");
    if meow_store::js::trim_js(message).is_empty() && images.is_empty() && documents.is_empty() {
        return invalid_request("message must be a non-empty string");
    }
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);
    let Some(current_path) = current_side_file(&state) else {
        return error(
            StatusCode::CONFLICT,
            "no_session",
            "No active side session. Create one first.",
        );
    };
    if let Some(queue_id) = value.get("queueId") {
        // Node 判的是原始字符串的 `.length`（`server.ts:5227`），trim 只用于判空。
        let valid = queue_id.as_str().is_some_and(|id| {
            !meow_store::js::trim_js(id).is_empty() && utf16_len(id) <= MAX_QUEUE_ID_CHARS
        });
        if !valid {
            return invalid_request("queueId must be a non-empty string");
        }
    }
    let sessions_state = side_session_state(&current_path);
    if sessions_state.compacting.load(Ordering::SeqCst) {
        return error(
            StatusCode::CONFLICT,
            "session_busy",
            "侧边对话还在生成或压缩上下文，请稍后再试。",
        );
    }
    if !images.is_empty() && !accepts_images(runtime.active_provider().as_ref()) {
        return error(
            StatusCode::BAD_REQUEST,
            "vision_disabled",
            "当前模型未开启识图。请在设置 → 模型里勾选「图片」输入模态后再发送图片。",
        );
    }
    let queue_id = value
        .get("queueId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let interrupt = value.get("interrupt").and_then(Value::as_bool) == Some(true);
    let text = message.to_owned();
    let session_id = SessionStore::load(&current_path)
        .ok()
        .and_then(|store| store.id().ok());
    let mut steered = false;

    {
        let _submit = sessions_state
            .submit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if sessions_state.running.load(Ordering::SeqCst) {
            let id = sessions_state.queue.push(queue_id, text, images, documents);
            if interrupt {
                // `prompt(..., interrupt: true)`：入队后立即 `steerQueuedPrompt`，失败不丢消息。
                steered = steer_locked(&sessions_state, &id, session_id.as_deref()).is_ok();
            }
        } else {
            sessions_state.running.store(true, Ordering::SeqCst);
            let Some(sender) = ensure_actor(&state, &runtime, &current_path) else {
                sessions_state.running.store(false, Ordering::SeqCst);
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "cannot start the side turn thread",
                );
            };
            let job = SideJob::Turn {
                queue_id,
                text,
                images,
                documents,
            };
            if sender.send(job).is_err() {
                sessions_state.running.store(false, Ordering::SeqCst);
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "the side turn thread is gone",
                );
            }
        }
    }
    if steered && let Some(session_id) = session_id {
        crate::node_peer::emit_hook(
            "interrupt",
            serde_json::json!({
                "hook": "interrupt",
                "sessionId": session_id,
                "reason": "steer",
                "source": "user",
            }),
        );
    }
    json_response(
        StatusCode::ACCEPTED,
        &serde_json::json!({ "accepted": true }),
    )
}

/// `steerQueuedPrompt` 的队列部分（调用方持有 `submit` 锁）。
fn steer_locked(
    sessions_state: &SideSessionState,
    id: &str,
    session_id: Option<&str>,
) -> Result<(), String> {
    let moved = {
        let mut items = sessions_state
            .queue
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(index) = items.iter().position(|item| item.id == id) else {
            return Err("Queued prompt not found.".to_owned());
        };
        if !sessions_state.running.load(Ordering::SeqCst) {
            return Err("No active turn to steer.".to_owned());
        }
        let item = items.remove(index).expect("index was just found");
        items.push_front(item);
        true
    };
    if moved {
        sessions_state.abort.abort();
        if let Some(session_id) = session_id {
            crate::routes_prompt::cancel_session(session_id);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 队列三条（`server.ts:5258` / `:5272` / `:5295`）
// ---------------------------------------------------------------------------

fn required_id(body: &Value) -> Result<String, Response> {
    match body.get("id") {
        Some(Value::String(text)) if !meow_store::js::trim_js(text).is_empty() => Ok(text.clone()),
        _ => Err(invalid_request("id must be a non-empty string")),
    }
}

fn not_queued() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "not_queued",
        "Queued prompt not found.",
    )
}

fn queued_prompts_json(queue: &SideQueue) -> Value {
    Value::Array(
        queue
            .snapshots()
            .into_iter()
            .map(|item| serde_json::json!({ "id": item.id, "text": item.text }))
            .collect(),
    )
}

/// `POST /side/session/queue/remove { id }`。
pub async fn side_queue_remove(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "id") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let id = match required_id(&value) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Some(path) = current_side_file(&state) else {
        return not_queued();
    };
    let sessions_state = side_session_state(&path);
    if !sessions_state.queue.remove(&id) {
        return not_queued();
    }
    flush_queue_spool(&path, &sessions_state);
    json_response(StatusCode::OK, &serde_json::json!({ "removed": true }))
}

/// `POST /side/session/queue/reorder { id, beforeId? }`。
pub async fn side_queue_reorder(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "id") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let id = match required_id(&value) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Some(before) = value.get("beforeId") {
        let valid = before.is_null()
            || matches!(before, Value::String(text) if !meow_store::js::trim_js(text).is_empty());
        if !valid {
            return invalid_request("beforeId must be a string or null");
        }
    }
    let before_id = value.get("beforeId").and_then(Value::as_str);
    let Some(path) = current_side_file(&state) else {
        return not_queued();
    };
    let queue = side_queue(&path);
    if !queue.reorder(&id, before_id) {
        return not_queued();
    }
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "reordered": true, "queuedPrompts": queued_prompts_json(&queue) }),
    )
}

/// `POST /side/session/queue/edit { id, message }`。
pub async fn side_queue_edit(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "id") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let id = match required_id(&value) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !meow_store::js::trim_js(message).is_empty());
    let Some(message) = message else {
        return invalid_request("message must be a non-empty string");
    };
    let Some(path) = current_side_file(&state) else {
        return not_queued();
    };
    let sessions_state = side_session_state(&path);
    let queue = sessions_state.queue.clone();
    if !queue.edit(&id, message) {
        return not_queued();
    }
    flush_queue_spool(&path, &sessions_state);
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "edited": true, "queuedPrompts": queued_prompts_json(&queue) }),
    )
}

// ---------------------------------------------------------------------------
// steer / abort（`server.ts:5329` / `:5349`）
// ---------------------------------------------------------------------------

/// `POST /side/session/steer { id }`。
pub async fn side_session_steer(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "id") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let id = match required_id(&value) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Some(path) = current_side_file(&state) else {
        return error(
            StatusCode::CONFLICT,
            "not_steerable",
            "Queued prompt not found.",
        );
    };
    let sessions_state = side_session_state(&path);
    let session_id = SessionStore::load(&path)
        .ok()
        .and_then(|store| store.id().ok());
    let _submit = sessions_state
        .submit
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match steer_locked(&sessions_state, &id, session_id.as_deref()) {
        Ok(()) => {
            if let Some(session_id) = session_id {
                crate::node_peer::emit_hook(
                    "interrupt",
                    serde_json::json!({
                        "hook": "interrupt",
                        "sessionId": session_id,
                        "reason": "steer",
                        "source": "user",
                    }),
                );
            }
            json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
        }
        Err(message) => error(StatusCode::CONFLICT, "not_steerable", message),
    }
}

/// `POST /side/session/abort`：清空队列（`reason: "aborted"`）并置中止旗标。
pub async fn side_session_abort(State(state): State<AppState>) -> Response {
    let Some(path) = current_side_file(&state) else {
        return success();
    };
    let sessions_state = side_session_state(&path);
    let _submit = sessions_state
        .submit
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let removed = sessions_state.queue.take_all();
    let removals: Vec<(String, String)> = removed
        .into_iter()
        .map(|item| (item.id, "aborted".to_owned()))
        .collect();
    if !removals.is_empty() {
        // Node 的 `abort()` 是同步方法：`void clearQueuedPrompts("aborted")`，不等待落盘。
        if let Some(receiver) = send_removals(&sessions_state, &removals) {
            drop(receiver);
        } else {
            append_removals_direct(&path, &removals);
        }
    }
    sessions_state.abort.abort();
    // 打断正在进行的流（Node：turnAbort.abort()）；读 id 失败时至少旗标已置位
    let mut session_id = None;
    if let Ok(store) = SessionStore::load(&path) {
        if let Ok(id) = store.id() {
            crate::routes_prompt::cancel_session(&id);
            session_id = Some(id);
        }
    }
    if let Some(session_id) = session_id {
        crate::node_peer::emit_hook(
            "interrupt",
            serde_json::json!({
                "hook": "interrupt",
                "sessionId": session_id,
                "reason": "user_abort",
                "source": "user",
            }),
        );
    }
    success()
}

/// `POST /side/approval/response { callId?, approved? }`（`server.ts:5355`）。
pub async fn side_approval_response(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "callId") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let call_id = js_string_or_empty(value.get("callId"));
    let approved = value.get("approved").is_some_and(js_truthy);
    let remember = value
        .get("remember")
        .and_then(Value::as_str)
        .and_then(meow_core::approval::ApprovalRemember::parse);
    let decision = if approved {
        match remember {
            Some(remember) => {
                meow_core::approval::ApprovalDecision::ApprovedWithRemember { remember }
            }
            None => meow_core::approval::ApprovalDecision::Approved,
        }
    } else {
        meow_core::approval::ApprovalDecision::Denied { feedback: None }
    };
    let _ = state.approvals().resolve(&call_id, decision);
    success()
}

// ---------------------------------------------------------------------------
// 模型 / 审批模式 / 会话模式 / 上下文 / 压缩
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
    provider
        .get(key)
        .map(|value| JsValue::parse(&value.to_string()).unwrap_or(JsValue::Undefined))
        .unwrap_or(JsValue::Undefined)
}

fn approval_settings(mode: &str, provider: &Value) -> JsValue {
    settings_value(&[
        ("approvalMode", JsValue::from(mode)),
        ("providerId", field_of(provider, "id")),
        ("model", field_of(provider, "model")),
    ])
}

/// `persistSessionSettings`：`approvalMode, providerId, model[, reasoningEffort]`。
fn persist_settings(approval: &str, provider: &Value) -> JsValue {
    let effort = provider
        .get("reasoningEffort")
        .filter(|effort| js_truthy(effort))
        .map_or(JsValue::Undefined, |value| {
            JsValue::parse(&value.to_string()).unwrap_or(JsValue::Undefined)
        });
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

fn mode_note_text(mode: &str) -> String {
    let prompt = if mode == "plan" {
        PLAN_MODE_PROMPT
    } else {
        GOAL_MODE_PROMPT
    };
    format!("{MODE_NOTE_PREFIX} {mode} (supersedes earlier mode notes):\n{prompt}")
}

fn append_settings(path: &Path, settings: &JsValue) {
    if let Ok(mut store) = SessionStore::load(path) {
        let _ = store.append_session_settings(settings);
        let _ = store.flush();
        let _ = store.close();
    }
}

fn append_mode_note(path: &Path, settings: &JsValue, mode: &str) -> Option<String> {
    let mut store = SessionStore::load(path).ok()?;
    let session_id = store.id().ok();
    let _ = store.append_session_settings(settings);
    if mode != "default" {
        let prefix = format!("{MODE_NOTE_PREFIX} {mode}");
        let visible = meow_core::compaction_hook::effective_messages(store.entries())
            .iter()
            .any(|message| {
                message.get("role").and_then(Value::as_str) == Some("user")
                    && message
                        .get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|content| content.starts_with(&prefix))
            });
        if !visible {
            let _ = store.append_context_note(mode_note_text(mode), "plan");
        }
    }
    let _ = store.flush();
    let _ = store.close();
    session_id
}

fn publish_mode(state: &AppState, session_id: &str, mode: &str) {
    let event_mode = match mode {
        "plan" => EventSessionMode::Plan,
        "goal" => EventSessionMode::Goal,
        _ => EventSessionMode::Default,
    };
    let event = MeowEvent::new(EventPayload::SessionModeEvent(SessionModeEvent {
        session_id: session_id.to_owned(),
        mode: event_mode,
    }));
    if let Ok(mut value) = serde_json::from_str::<Value>(&event.to_json_string()) {
        if let Some(object) = value.as_object_mut() {
            object.insert("side".to_owned(), Value::Bool(true));
        }
        state.inner.events.publish(&value);
    }
}

/// `PUT /side/session/model { provider?, modelId?, reasoningEffort? }`。
pub async fn side_session_model_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "modelId") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);
    let before_provider = runtime.active_provider();
    let provider_value = value.get("provider");
    let model_id = value.get("modelId");
    let has_model = model_id.is_some_and(js_truthy);
    // `String(body.provider ?? "")`：setModel / setReasoningEffort 的入参。
    let provider_text = js_string_or_empty(provider_value);

    let mut working = crate::provider_registry::providers();
    let mut provider_changed = false;

    if has_model {
        let Some(index) = working.iter().position(|provider| {
            provider.get("id").and_then(Value::as_str) == Some(provider_text.as_str())
        }) else {
            return invalid_request(format!("Unknown provider: {provider_text}"));
        };
        let model = js_string_or_empty(model_id);
        if let Value::Object(provider) = &mut working[index] {
            provider.insert("model".to_owned(), Value::from(model.clone()));
        }
        runtime.set_provider_selection(Some(provider_text.clone()));
        runtime.set_model_override(model);
    } else if let Some(raw_provider) = provider_value.filter(|value| js_truthy(value)) {
        // `setActiveProvider(body.provider)`：严格相等，raw 值必须本身是字符串才能命中。
        let matched = raw_provider.as_str().and_then(|id| {
            working
                .iter()
                .position(|provider| provider.get("id").and_then(Value::as_str) == Some(id))
        });
        let Some(index) = matched else {
            return invalid_request(format!("Unknown provider: {}", js_value_text(raw_provider)));
        };
        if working[index].get("enabled").and_then(Value::as_bool) == Some(false) {
            return invalid_request(format!(
                "Provider is disabled: {}",
                js_value_text(raw_provider)
            ));
        }
        let next_provider = js_value_text(raw_provider);
        let same_provider = runtime
            .provider_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_deref()
            == Some(next_provider.as_str());
        provider_changed = !same_provider;
        runtime.set_provider_selection(Some(next_provider));
        // 只在「换到另一家 provider」时清掉会话自己的 model/effort 覆盖；
        // 同一家 provider 重复选择时保留已有的模型 / 思考强度选择（Node 不改 provider.model）。
        if provider_changed {
            runtime.clear_model_overrides();
        }
    }

    let mut lines: Vec<JsValue> = Vec::new();
    let approval = runtime.approval_mode();
    let configured = working.iter().position(|provider| {
        provider.get("id").and_then(Value::as_str) == Some(provider_text.as_str())
    });
    if has_model && let Some(index) = configured {
        runtime.with_overrides(&mut working[index]);
        if let Some(active) = resolve_active(&working, Some(index)) {
            lines.push(persist_settings(&approval, &working[active]));
        }
    }
    // 真正换到另一家 provider（没有 modelId / effort）时也记进这条侧边会话，重开后仍是这个选择；
    // 重复选择同一家不额外落盘，保持既有会话文件形状。
    if !has_model
        && provider_changed
        && value.get("reasoningEffort").is_none()
        && let Some(index) = configured
    {
        lines.push(persist_settings(&approval, &working[index]));
    }
    if let Some(effort) = value.get("reasoningEffort") {
        let Some(index) = configured else {
            return invalid_request(format!("Unknown provider: {provider_text}"));
        };
        runtime.with_overrides(&mut working[index]);
        let effort_text = js_string_or_empty(Some(effort));
        if let Value::Object(provider) = &mut working[index] {
            match effort {
                value if js_truthy(value) => {
                    provider.insert(
                        "reasoningEffort".to_owned(),
                        Value::from(effort_text.clone()),
                    );
                }
                _ => {
                    provider.remove("reasoningEffort");
                }
            }
        }
        runtime.set_effort_override((!effort_text.is_empty()).then_some(effort_text));
        if let Some(active) = resolve_active(&working, Some(index)) {
            lines.push(persist_settings(&approval, &working[active]));
        }
    }

    let mut session_id = String::new();
    if let Some(path) = current_side_file(&state) {
        if let Ok(mut store) = SessionStore::load(&path) {
            session_id = store.id().unwrap_or_default();
            for settings in &lines {
                let _ = store.append_session_settings(settings);
            }
            let _ = store.flush();
            let _ = store.close();
        }
    }
    let after_provider = runtime.active_provider();
    if !session_id.is_empty() {
        crate::routes_session_settings::emit_model_switch(
            &session_id,
            before_provider.as_ref(),
            after_provider.as_ref(),
            "user",
        );
    }
    success()
}

/// `GET /side/session/permissions` → `{ mode }`。
pub async fn side_permissions_get(State(state): State<AppState>) -> Response {
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);
    mode_response(&runtime.approval_mode())
}

/// `PUT /side/session/permissions { mode }`。
pub async fn side_permissions_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "mode") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mode = value.get("mode");
    if !is_approval_mode(mode.and_then(Value::as_str)) {
        return invalid_request(format!(
            "mode must be \"read-only\", \"ask\", \"auto\", or \"full\", got {}",
            js_text(mode)
        ));
    }
    let normalized = normalize_approval_mode(mode.and_then(Value::as_str));
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);
    runtime.set_approval_mode(normalized);
    let Some(path) = current_side_file(&state) else {
        return mode_response(normalized);
    };
    let Some(provider) = runtime.active_provider() else {
        return invalid_request("No configured model provider.");
    };
    append_settings(&path, &approval_settings(normalized, &provider));
    mode_response(normalized)
}

/// `PUT /side/session/mode { mode }`。
pub async fn side_mode_put(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match object_body(&body, "mode") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mode = value.get("mode");
    if !is_session_mode(mode.and_then(Value::as_str)) {
        return invalid_request(format!(
            "mode must be \"default\", \"plan\", or \"goal\", got {}",
            js_text(mode)
        ));
    }
    let normalized = normalize_session_mode(mode.and_then(Value::as_str));
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);
    runtime.set_chat_mode(normalized);
    let Some(path) = current_side_file(&state) else {
        return mode_response(normalized);
    };
    let settings = mode_settings(normalized);
    let session_id = append_mode_note(&path, &settings, normalized);
    if let Some(session_id) = session_id {
        publish_mode(&state, &session_id, normalized);
    }
    mode_response(normalized)
}

/// `GET /side/session/context`。
pub async fn side_session_context(State(state): State<AppState>) -> Response {
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);
    let provider = runtime.active_provider();
    let context_window = provider_number(provider.as_ref(), "contextWindow");
    let max_tokens = provider_number(provider.as_ref(), "maxTokens");
    let without_session = || {
        respond_value(crate::routes_session_runtime::context_usage(
            &crate::routes_session_runtime::ContextUsageInputs {
                context_window,
                max_tokens,
                session: None,
            },
        ))
    };
    let Some(current) = load_side_session(&state) else {
        return without_session();
    };
    let effective = meow_core::compaction_hook::effective_messages(&current.entries);
    let anchor = meow_core::resume::last_chat_usage_anchor(&current.entries).map(|anchor| {
        meow_context::compaction::ContextUsageAnchor {
            input_tokens: anchor.input_tokens,
            message_count: anchor.message_count as f64,
        }
    });
    // 工具目录与 system 装配跟侧边回合 `run_turn_job` 同口径：
    // tool_catalog + admit（治理默认 goal 开启）+ 插件动态工具；指令 / 增量段走
    // `routes_prompt::system_parts`。
    let mut tool_list = crate::routes_prompt::tool_catalog_for(provider.as_ref());
    tool_list.extend(crate::routes_prompt::plugin_tool_definitions_async().await);
    let tools = Value::Array(tool_list);
    let cwd = current
        .entries
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
        .unwrap_or_default();
    let home = crate::tool_misc::default_home_dir();
    let parts = (!cwd.is_empty()).then(|| {
        let workspace = std::path::PathBuf::from(&cwd);
        let approval = crate::routes_prompt::approval_mode_from(&current.entries);
        crate::routes_prompt::system_parts(&current.entries, &workspace, &home, &approval)
    });
    respond_value(crate::routes_session_runtime::context_usage(
        &crate::routes_session_runtime::ContextUsageInputs {
            context_window,
            max_tokens,
            session: Some(crate::routes_session_runtime::ContextSessionInputs {
                effective_messages: &effective,
                tools: &tools,
                instructions: parts
                    .as_ref()
                    .and_then(|parts| parts.instructions.as_deref()),
                skill_tokens: parts
                    .as_ref()
                    .and_then(|parts| parts.skill_index.as_deref())
                    .map(|index| meow_context::estimate::estimate_tokens(index, None))
                    .unwrap_or(0.0),
                skill_count: parts
                    .as_ref()
                    .map(|parts| parts.skill_count as f64)
                    .unwrap_or(0.0),
                system_prompt: parts
                    .as_ref()
                    .map(|parts| parts.baseline.as_str())
                    .unwrap_or(""),
                system_segments: parts
                    .as_ref()
                    .map(|parts| parts.segments.as_slice())
                    .unwrap_or(&[]),
                anchor,
            }),
        },
    ))
}

fn has_uncompacted_messages(entries: &[JsValue]) -> bool {
    let last_summary = entries.iter().rposition(|entry| {
        matches!(
            entry_kind(entry).as_deref(),
            Some("compaction_summary" | "native_compaction")
        )
    });
    let start = last_summary.map(|index| index + 1).unwrap_or(0);
    entries[start..]
        .iter()
        .any(|entry| entry_kind(entry).as_deref() == Some("message"))
}

/// `POST /side/session/compact`。
pub async fn side_session_compact(State(state): State<AppState>) -> Response {
    let runtime = runtime_for_state(&state);
    runtime.ensure_restored(&state);
    let Some(path) = current_side_file(&state) else {
        return invalid_request("No active session. Create a session first.");
    };
    let sessions_state = side_session_state(&path);
    if sessions_state.compacting.load(Ordering::SeqCst) {
        return error(
            StatusCode::CONFLICT,
            "compaction_running",
            "正在压缩对话历史，请稍候。",
        );
    }
    if sessions_state.running.load(Ordering::SeqCst) {
        return invalid_request("A turn is already running.");
    }
    let Some(current) = load_side_session(&state) else {
        return invalid_request("No active session. Create a session first.");
    };
    if !has_uncompacted_messages(&current.entries) {
        return invalid_request("Nothing to compact yet.");
    }
    if runtime.active_provider().is_none() {
        return invalid_request("No configured model provider.");
    }
    sessions_state.compacting.store(true, Ordering::SeqCst);
    let Some(sender) = ensure_actor(&state, &runtime, &path) else {
        sessions_state.compacting.store(false, Ordering::SeqCst);
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "cannot start the side turn thread",
        );
    };
    let (reply, receiver) = tokio::sync::oneshot::channel();
    if sender.send(SideJob::Compact { reply }).is_err() {
        sessions_state.compacting.store(false, Ordering::SeqCst);
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "the side turn thread is gone",
        );
    }
    let result = receiver.await.unwrap_or_else(|_| {
        Err("The side turn thread ended before compaction finished.".to_owned())
    });
    sessions_state.compacting.store(false, Ordering::SeqCst);
    match result {
        Ok(()) => success(),
        Err(message) => invalid_request(message),
    }
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

/// 14 条侧栏写侧路由。挂进 `lib.rs::build`：`.merge(routes_side_write::router(state.clone()))`。
pub fn router(_state: AppState) -> Router<AppState> {
    Router::new()
        .route("/side/session/new", post(side_session_new))
        .route("/side/session/prompt", post(side_session_prompt))
        .route("/side/session/queue/remove", post(side_queue_remove))
        .route("/side/session/queue/reorder", post(side_queue_reorder))
        .route("/side/session/queue/edit", post(side_queue_edit))
        .route("/side/session/steer", post(side_session_steer))
        .route("/side/session/abort", post(side_session_abort))
        .route("/side/approval/response", post(side_approval_response))
        .route("/side/session/model", put(side_session_model_put))
        .route(
            "/side/session/permissions",
            get(side_permissions_get).put(side_permissions_put),
        )
        .route("/side/session/mode", put(side_mode_put))
        .route("/side/session/context", get(side_session_context))
        .route("/side/session/compact", post(side_session_compact))
}
